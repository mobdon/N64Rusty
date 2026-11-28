//! Replacements for the console's system library: threads, message queues,
//! events, timers, and the device managers (video, cartridge DMA, serial
//! controllers, RSP tasks, audio).
//!
//! Guest threads are host threads, but only one runs at a time: it holds
//! the baton (`State::current`). The shared [`Ctx`] is only touched by the
//! baton holder. A switch saves the CPU registers of the thread giving up
//! the baton and the next thread restores its own. Switches happen only at
//! system calls (blocking receives, sends that wake a higher-priority
//! thread, priority changes, thread starts), which is how the console's
//! priority scheduling behaves apart from interrupt preemption.
//!
//! Time is virtual (`Ctx::clock`). When every thread is waiting, time jumps
//! to the next event: a video retrace (60 per second) or a timer. A thread
//! at priority 0 (the idle thread) is never resumed; it only exists to be
//! preempted.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::panic::{self, AssertUnwindSafe};
use std::sync::atomic::{AtomicPtr, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};

use n64rusty_runtime::{sx32, Ctx, Flash, FlashOp, GuestFn};

use crate::devices::{Devices, Pad};
use crate::save::Save;
use crate::PHYS_MASK;

mod printf;
#[cfg(test)]
use printf::c_float;
use printf::format_guest;

/// COP0 Count ticks per second (half the 93.75 MHz CPU clock).
pub const COUNT_HZ: u64 = 46_875_000;
/// Ticks between NTSC video retraces.
pub const TICKS_PER_FRAME: u64 = COUNT_HZ / 60;

/// System event numbers used by `osSetEventMesg`.
pub mod event {
    /// The RSP finished a task (`OS_EVENT_SP`).
    pub const SP: u32 = 4;
    /// A serial (controller, EEPROM) transfer finished (`OS_EVENT_SI`).
    pub const SI: u32 = 5;
    /// The audio interface took the next buffer (`OS_EVENT_AI`).
    pub const AI: u32 = 6;
    /// A video retrace (`OS_EVENT_VI`).
    pub const VI: u32 = 7;
    /// A cartridge (PI) transfer finished (`OS_EVENT_PI`).
    pub const PI: u32 = 8;
    /// The RDP finished drawing (`OS_EVENT_DP`).
    pub const DP: u32 = 9;
}

/// Field offsets of an `OSMesgQueue` in guest memory.
mod mq {
    /// The queue of threads blocked on an empty queue (`mtqueue`).
    pub const EMPTY_QUEUE: u32 = 0;
    /// The queue of threads blocked on a full queue (`fullqueue`).
    pub const FULL_QUEUE: u32 = 4;
    /// Messages in the queue (`validCount`).
    pub const VALID: u32 = 8;
    /// The slot of the first message (`first`).
    pub const FIRST: u32 = 12;
    /// Slots in the buffer (`msgCount`).
    pub const COUNT: u32 = 16;
    /// The message buffer's address (`msg`).
    pub const BUF: u32 = 20;
}

/// Field offsets of an `OSThread` in guest memory.
mod thread {
    /// Priority (`priority`).
    pub const PRIORITY: u32 = 4;
    /// The id the game gave it (`id`).
    pub const ID: u32 = 0x14;
}

/// Field offsets of an `OSTimer` in guest memory.
mod timer {
    /// The next timer in the library's list (`next`).
    pub const NEXT: u32 = 0;
    /// The previous timer in the library's list (`prev`).
    pub const PREV: u32 = 4;
    /// Ticks between repeats, 64-bit (`interval`).
    pub const INTERVAL: u32 = 8;
    /// Ticks to the first message, 64-bit (`value`).
    pub const VALUE: u32 = 0x10;
    /// The queue it posts to (`mq`).
    pub const MQ: u32 = 0x18;
    /// The message it posts (`msg`).
    pub const MSG: u32 = 0x1C;
}

/// Field offsets of an `OSIoMesg` (a PI transfer request) in guest memory.
mod io_mesg {
    /// The message type, 16-bit (`hdr.type`).
    pub const TYPE: u32 = 0;
    /// The priority, 8-bit (`hdr.pri`).
    pub const PRI: u32 = 2;
    /// The queue told when the transfer is done (`hdr.retQueue`).
    pub const RET_QUEUE: u32 = 4;
    /// RAM address (`dramAddr`).
    pub const DRAM_ADDR: u32 = 8;
    /// Device address (`devAddr`).
    pub const DEV_ADDR: u32 = 0x0C;
    /// Bytes to move (`size`).
    pub const SIZE: u32 = 0x10;
    /// The handle of the device (`piHandle`).
    pub const PI_HANDLE: u32 = 0x14;
}

/// Field offsets of an `OSPiHandle` in guest memory.
mod pi_handle {
    /// Bus latency, 8-bit (`latency`).
    pub const LATENCY: u32 = 5;
    /// Bus page size, 8-bit (`pageSize`).
    pub const PAGE_SIZE: u32 = 6;
    /// Bus release duration, 8-bit (`relDuration`).
    pub const RELEASE: u32 = 7;
    /// Bus pulse width, 8-bit (`pulse`).
    pub const PULSE: u32 = 8;
    /// The device's base address (`baseAddress`).
    pub const BASE: u32 = 0x0C;
    /// Bytes in the whole structure.
    pub const SIZE: u32 = 0x74;
}

/// Keys of the timers the host sets for its own events (see
/// `post_event_at`): small numbers below any guest timer, whose keys are
/// the timers' addresses.
mod event_timer {
    /// A graphics task's RSP end.
    pub const GFX_SP: u32 = 1;
    /// A graphics task's RDP end.
    pub const GFX_DP: u32 = 2;
    /// Any other task's RSP end.
    pub const TASK_SP: u32 = 3;
    /// The next audio buffer starting.
    pub const AI: u32 = 4;
}

/// Audio interface registers games may read straight.
mod ai_reg {
    /// `AI_LEN_REG`: bytes left of the playing buffer.
    pub const LEN: u32 = 0x0450_0004;
    /// `AI_STATUS_REG`: full and busy bits.
    pub const STATUS: u32 = 0x0450_000C;
}

/// Flash chip modes (the top byte of the last mode command, as
/// `Flash::mode` keeps it) that a PI transfer acts on.
mod flash_mode {
    /// Reads the array.
    pub const READ: u8 = 0xF0;
    /// Reads the chip's identity.
    pub const ID: u8 = 0xE1;
    /// A write fills the page buffer.
    pub const PAGE_BUFFER: u8 = 0xB4;
}

/// PIF command block bytes, and the controller and EEPROM commands in it.
mod pif {
    /// Ends the command block.
    pub const END: u8 = 0xFE;
    /// Padding, skipped.
    pub const PAD: u8 = 0xFF;
    /// Also skipped.
    pub const SKIP: u8 = 0xFD;
    /// A zero length byte: nothing for this channel, go to the next.
    pub const NEXT_CHANNEL: u8 = 0;
    /// Set in the reply length when a command got no reply.
    pub const NO_REPLY: u8 = 0x80;
    /// Device type and status.
    pub const STATUS: u8 = 0x00;
    /// Reset, which answers as status.
    pub const RESET: u8 = 0xFF;
    /// Buttons and stick.
    pub const READ_BUTTONS: u8 = 0x01;
    /// Reads 32 bytes of a controller pak.
    pub const PAK_READ: u8 = 0x02;
    /// Writes 32 bytes of a controller pak.
    pub const PAK_WRITE: u8 = 0x03;
    /// Reads one 8-byte EEPROM block.
    pub const EEPROM_READ: u8 = 0x04;
    /// Writes one 8-byte EEPROM block.
    pub const EEPROM_WRITE: u8 = 0x05;
}

/// Guest address of the cartridge handle `osCartRomInit` returns. Low RAM
/// between the boot information and the game is free.
const CART_HANDLE: u32 = 0x8000_0340;

/// How a run ended.
#[derive(Clone, Debug)]
pub enum Outcome {
    /// Reached the frame limit.
    Frames(u64),
    /// A guest thread panicked.
    Panic(String),
    /// Every thread waits and no event can wake one.
    Deadlock(String),
    /// The boot code returned without starting a thread.
    Returned,
    /// No retrace for [`HANG_WALL`] of host time: a guest loop that makes
    /// no calls, so virtual time cannot move. Threads and recent calls.
    Hang(String),
    /// Ended from outside by [`stop`]: the player went to another game.
    Stopped,
}

/// Host time without a single retrace after which a run counts as hung.
/// A game frame takes milliseconds headless; any call advances the clock.
pub const HANG_WALL: std::time::Duration = std::time::Duration::from_secs(5);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Wait {
    Recv(u32),
    Send(u32),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TState {
    Stopped,
    Ready,
    Waiting(Wait),
    Dead,
}

struct Regs {
    r: [u64; 32],
    hi: u64,
    lo: u64,
    f: [u64; 32],
    fcr31: u32,
    fr: bool,
    status: u32,
}

impl Regs {
    fn save(c: &Ctx) -> Box<Self> {
        Box::new(Regs {
            r: c.r,
            hi: c.hi,
            lo: c.lo,
            f: c.f,
            fcr31: c.fcr31,
            fr: c.fr,
            status: c.cop0[COP0_STATUS],
        })
    }

    fn load(&self, c: &mut Ctx) {
        c.r = self.r;
        c.hi = self.hi;
        c.lo = self.lo;
        c.f = self.f;
        c.fcr31 = self.fcr31;
        c.fr = self.fr;
        c.cop0[COP0_STATUS] = self.status;
    }
}

struct Thread {
    id: u32,
    pri: i32,
    state: TState,
    entry: u32,
    arg: u32,
    sp: u32,
    spawned: bool,
    regs: Option<Box<Regs>>,
    /// Order of becoming ready, for round robin among equal priorities.
    seq: u64,
    /// Which osCreateThread made this thread. A game may create a new
    /// thread in the memory of one that is only stopped; the host thread
    /// left from the old one must then never run again.
    generation: u64,
    /// Woken only when this thread gets the CPU, so a switch wakes one
    /// host thread instead of all of them.
    cv: Arc<Condvar>,
}

thread_local! {
    /// The generation of the guest thread this host thread runs.
    static GENERATION: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Whether this host thread still runs the guest thread `id`.
fn still_mine(st: &State, id: u32) -> bool {
    st.threads
        .get(&id)
        .is_some_and(|t| t.generation == GENERATION.with(|g| g.get()))
}

struct Timer {
    at: u64,
    interval: u64,
    mq: u32,
    msg: u32,
}

/// Everything the system library replacements keep.
pub struct State {
    threads: BTreeMap<u32, Thread>,
    current: Option<u32>,
    seq: u64,
    events: HashMap<u32, (u32, u32)>,
    vi: Option<(u32, u32, u32)>,
    timers: BTreeMap<u32, Timer>,
    next_vi: u64,
    /// What `osSetTime` added to the clock for `osGetTime`. The clock
    /// itself (Count, retraces, timers) never goes back.
    time_offset: u64,
    /// Video retraces so far.
    pub frames: u64,
    frame_limit: u64,
    done: Option<Outcome>,
    rom: Arc<[u8]>,
    framebuffer: u32,
    devices: Box<dyn Devices>,
    save: Save,
    /// Cartridge DMA requests seen, each once, with the numbers of the
    /// first and the latest request that made it. A game that streams
    /// repeats the same few, so this stays as small as the distinct copies.
    dma_log: HashMap<Dma, (u64, u64)>,
    /// Cartridge DMA requests made, repeats included.
    dma_count: u64,
    /// What this run was set up with (flags and per-game config).
    /// `int_mask` is read from [`Os::int_mask`], which needs no lock.
    settings: Settings,
    /// The RCP interrupt lines (MI mask, bits 16 to 21 of an `OSIntMask`)
    /// as the game last set them; the CPU lines live in each thread's
    /// Status.
    rcp_mask: u32,
    /// The serial interface's 64 bytes of PIF RAM.
    pif: [u8; 64],
    /// Report text for a panic, filled by the panicking thread.
    report: String,
    /// The page buffer of a flash save chip.
    flash_page: [u8; 128],
    /// The audio interface's buffers, played on the guest clock.
    ai: Ai,
    /// The baton holder saw the run end and will never run guest code again.
    halted: bool,
    /// Message queues already warned about as unusable, so a thread
    /// blocked on one does not warn again at every reschedule.
    bad_queues: HashSet<u32>,
    /// A DMA running past the end of RAM was warned about, so a game that
    /// repeats it does not warn at every transfer.
    warned_dma_past_ram: bool,
}

/// One cartridge DMA request: (ROM offset, RAM address, length).
pub type Dma = (u32, u32, u32);

/// The RCP interrupt lines a run starts with: all six enabled.
const RCP_MASK_ALL: u32 = 0x3F;

impl State {
    /// A state with nothing running and no retrace due, for a run of
    /// `rom` set up with `settings` that ends at `frame_limit` retraces.
    fn new(
        rom: Arc<[u8]>,
        devices: Box<dyn Devices>,
        save: Save,
        settings: Settings,
        frame_limit: u64,
    ) -> Self {
        State {
            threads: BTreeMap::new(),
            current: None,
            seq: 0,
            events: HashMap::new(),
            vi: None,
            timers: BTreeMap::new(),
            next_vi: u64::MAX,
            time_offset: 0,
            frames: 0,
            frame_limit,
            done: None,
            rom,
            framebuffer: 0,
            devices,
            save,
            dma_log: HashMap::new(),
            dma_count: 0,
            settings,
            rcp_mask: RCP_MASK_ALL,
            pif: [0; 64],
            report: String::new(),
            flash_page: [0xFF; 128],
            ai: Ai::default(),
            halted: false,
            bad_queues: HashSet::new(),
            warned_dma_past_ram: false,
        }
    }

    /// Notes a cartridge DMA request.
    fn log_dma(&mut self, dma: Dma) {
        self.dma_count += 1;
        let n = self.dma_count;
        self.dma_log.entry(dma).or_insert((n, n)).1 = n;
    }

    /// The cartridge DMA requests seen, each once, ordered by the latest
    /// request that made it (the last is the most recent).
    fn dma_copies(&self) -> Vec<Dma> {
        self.dma_copies_by(|&(_, latest)| latest)
    }

    /// The cartridge DMA requests seen, each once, ordered by the first
    /// request that made it.
    fn dma_copies_by_first(&self) -> Vec<Dma> {
        self.dma_copies_by(|&(first, _)| first)
    }

    /// The copies in `dma_log`, ordered by `key` of their (first, latest)
    /// request numbers.
    fn dma_copies_by(&self, key: impl Fn(&(u64, u64)) -> u64) -> Vec<Dma> {
        let mut copies: Vec<(u64, Dma)> = self.dma_log.iter().map(|(&d, n)| (key(n), d)).collect();
        copies.sort_unstable();
        copies.into_iter().map(|(_, d)| d).collect()
    }
}

/// The audio interface's two-buffer queue, timed by the guest clock, so a
/// game that sizes its next buffer from what is left to play
/// (`osAiGetLength`) makes as much sound as the time that passed.
#[derive(Default)]
struct Ai {
    /// Samples per second (`osAiSetFrequency`).
    rate: u64,
    /// Queued buffers: when each ends (clock) and its length in bytes.
    queue: Vec<(u64, u32)>,
}

impl Ai {
    /// Queues `len` bytes at clock `now`, after what is already queued.
    /// Returns when the buffer starts playing.
    fn push(&mut self, now: u64, len: u32) -> Option<u64> {
        self.retire(now);
        if self.rate == 0 {
            return None;
        }
        let start = self.queue.last().map_or(now, |b| b.0.max(now));
        let ticks = u64::from(len / 4) * COUNT_HZ / self.rate;
        self.queue.push((start + ticks, len));
        Some(start)
    }

    /// Bytes still to play of the buffer playing at `now`.
    fn length(&mut self, now: u64) -> u32 {
        self.retire(now);
        let Some(&(end, len)) = self.queue.first() else {
            return 0;
        };
        let left = (end - now) * self.rate / COUNT_HZ * 4;
        (left.min(u64::from(len)) as u32) & !7
    }

    /// Status register: bit 31 when both buffers are taken, bit 30 busy.
    fn status(&mut self, now: u64) -> u32 {
        self.retire(now);
        match self.queue.len() {
            0 => 0,
            1 => 1 << 30,
            _ => 3 << 30,
        }
    }

    fn retire(&mut self, now: u64) {
        self.queue.retain(|b| b.0 > now);
    }
}

struct Os {
    state: Mutex<State>,
    cv: Condvar,
    ctx: AtomicPtr<Ctx>,
    /// [`Settings::int_mask`], fixed for the run: read without the lock by
    /// `interrupt`, which runs at every deadline.
    int_mask: bool,
    /// Where the interpreter was last, noted without the lock.
    positions: crate::interp::Positions,
}

thread_local! {
    /// The run this host thread belongs to. Each run has its own state, so
    /// threads of a stopped run, parked forever, never touch the next one.
    static MINE: std::cell::Cell<Option<&'static Os>> = const { std::cell::Cell::new(None) };
}

/// The newest run, for [`stop`] and [`release`] from outside its threads.
static LAST: AtomicPtr<Os> = AtomicPtr::new(std::ptr::null_mut());

fn last() -> Option<&'static Os> {
    // SAFETY: set only from a leaked box, never freed.
    unsafe { LAST.load(Ordering::Acquire).as_ref() }
}

/// Ends the newest run, as the player does to go to another game: the
/// thread on the CPU stops at its next system call or interrupt and no
/// guest thread runs again; [`run`] returns [`Outcome::Stopped`]. Returns
/// once that thread has stopped, or after two seconds of host time (a
/// guest loop that makes no calls cannot be stopped).
pub fn stop() {
    let Some(os) = last() else { return };
    let mut st = os.state.lock().unwrap_or_else(|e| e.into_inner());
    let running = st.done.is_none();
    if running {
        st.done = Some(Outcome::Stopped);
    }
    os.cv.notify_all();
    // A guest thread (a mod's hook) stopping its own run halts after it
    // returns: waiting here would only wait out the two seconds.
    if running && MINE.get().is_none() {
        let _ = os
            .cv
            .wait_timeout_while(st, std::time::Duration::from_secs(2), |s| !s.halted)
            .unwrap_or_else(|e| e.into_inner());
    }
}

/// Closes the newest run's devices (sound, window side) once it has ended:
/// its state is never freed, as parked threads keep using its lock.
pub fn release() {
    if let Some(os) = last() {
        let mut st = os.state.lock().unwrap_or_else(|e| e.into_inner());
        st.devices = Box::new(crate::devices::Headless);
        st.save = Save::in_memory();
    }
}

/// A memory write a run makes at each retrace from `from` to `to` (see
/// `--poke`): a debugging aid, for example to start a game somewhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Poke {
    /// First retrace the write is made at.
    pub from: u64,
    /// Last retrace the write is made at (inclusive).
    pub to: u64,
    /// Guest address written.
    pub addr: u32,
    /// Value written (its low `bytes` bytes).
    pub value: u32,
    /// 1, 2 or 4.
    pub bytes: u8,
}

/// What one run is set up with: debugging flags, per-game config values and
/// the interpreter's state. [`run`] keeps them in that run's own state, so
/// nothing carries over to the next game a player plays.
#[derive(Debug, Default)]
pub struct Settings {
    /// Memory writes made at retraces (`--poke`).
    pub pokes: Vec<Poke>,
    /// Where `--hash-out` writes `frame hash` for RAM at every retrace, to
    /// compare two runs (determinism, or translated code against the
    /// interpreter).
    pub hash_out: Option<std::io::BufWriter<std::fs::File>>,
    /// The Status word this game's library gives new threads (config name
    /// `thread_status`), or 0 for the usual one.
    pub thread_status: u32,
    /// Whether `os_set_int_mask` masks (a game asks with `int_mask` in its
    /// config); otherwise it reports every line enabled and masks nothing.
    pub int_mask: bool,
    /// Whether each controller reports a Rumble Pak (a game asks with
    /// `rumble` in its config; others see no pak).
    pub rumble: bool,
    /// Whether this run plays in a window, which ends the game when a mod
    /// asks for another one; a headless run stops itself.
    pub window: bool,
    /// The game's routine names by address, for the crash report.
    pub names: BTreeMap<u32, String>,
    /// What the interpreter keeps for this run (see [`with_interp`]).
    pub(crate) interp: crate::interp::Interp,
}

/// Where the interpreter of this thread's run was last (see
/// [`crate::interp::Positions`]).
pub(crate) fn positions() -> &'static crate::interp::Positions {
    &os().positions
}

/// Runs `f` on the interpreter state of this thread's run, holding the
/// run's lock: never call it with that lock held, and keep `f` short (no
/// disk work). Guest code, which the interpreter runs, never runs with the
/// state locked.
pub(crate) fn with_interp<R>(f: impl FnOnce(&mut crate::interp::Interp) -> R) -> R {
    f(&mut lock().settings.interp)
}

/// Whether the run of this thread, or else the newest run, plays in a
/// window (see [`Settings::window`]).
pub(crate) fn plays_in_window() -> bool {
    MINE.get().or_else(last).is_some_and(|os| {
        let st = os.state.lock().unwrap_or_else(|e| e.into_inner());
        st.settings.window
    })
}

/// A fast hash of RAM, 8 bytes at a time.
pub fn ram_hash(ram: &[u8]) -> u64 {
    ram.chunks(8).fold(0xCBF2_9CE4_8422_2325, |h, w| {
        let mut b = [0; 8];
        b[..w.len()].copy_from_slice(w);
        (h ^ u64::from_le_bytes(b))
            .wrapping_mul(0x0100_0000_01B3)
            .rotate_left(29)
    })
}

fn write_hash(c: &Ctx, st: &mut State, frame: u64) {
    use std::io::Write;
    if let Some(out) = st.settings.hash_out.as_mut() {
        // A short file would read as two runs that differ: stop instead.
        if let Err(e) =
            writeln!(out, "{frame} {:016x}", ram_hash(c.mem.bytes())).and_then(|()| out.flush())
        {
            panic!("--hash-out: {e}");
        }
    }
}

/// Parses a poke script: `frame[-last] addr value [bytes]` per line, frame
/// numbers in decimal (retraces), address and value in hex, bytes 1, 2 or 4
/// (default 4). `#` starts a comment.
pub fn parse_pokes(text: &str) -> Result<Vec<Poke>, String> {
    let hex = |t: &str| crate::parse_hex(t).ok();
    let mut out = Vec::new();
    for (n, line) in text.lines().enumerate() {
        let line = line.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split_whitespace().collect();
        let bad = || format!("line {}: expected `frame[-last] addr value [bytes]`", n + 1);
        let (Some(frames), Some(addr), Some(value)) = (f.first(), f.get(1), f.get(2)) else {
            return Err(bad());
        };
        let (from, to) = frames.split_once('-').unwrap_or((frames, frames));
        let bytes = f.get(3).map_or(Some(4), |b| b.parse().ok());
        match (from.parse(), to.parse(), hex(addr), hex(value), bytes) {
            (Ok(from), Ok(to), _, _, _) if from > to => {
                return Err(format!(
                    "line {}: last frame {to} is before first frame {from}",
                    n + 1
                ))
            }
            (Ok(from), Ok(to), Some(addr), Some(value), Some(bytes @ (1 | 2 | 4))) => {
                out.push(Poke {
                    from,
                    to,
                    addr,
                    value,
                    bytes,
                })
            }
            _ => return Err(bad()),
        }
    }
    Ok(out)
}

fn apply_pokes(c: &mut Ctx, st: &State, frame: u64) {
    for p in &st.settings.pokes {
        if (p.from..=p.to).contains(&frame) {
            match p.bytes {
                1 => c.mem.write_u8(p.addr, p.value as u8),
                2 => c.mem.write_u16(p.addr, p.value as u16),
                _ => c.mem.write_u32(p.addr, p.value),
            }
        }
    }
}

/// Text of the last panic, set by the panic hook.
pub static PANIC_MESSAGE: Mutex<String> = Mutex::new(String::new());

fn os() -> &'static Os {
    MINE.get().expect("system library state not set up")
}

fn lock() -> MutexGuard<'static, State> {
    os().state.lock().unwrap_or_else(|e| e.into_inner())
}

/// The shared context. Only the baton holder may call this.
#[allow(clippy::mut_from_ref)]
fn shared_ctx() -> &'static mut Ctx {
    // SAFETY: the pointer is set once from a context that lives for the
    // whole run, and only the thread holding the baton dereferences it.
    unsafe { &mut *os().ctx.load(Ordering::Acquire) }
}

// ---------------------------------------------------------------------------
// Argument helpers (o32 calling convention)
// ---------------------------------------------------------------------------

fn arg(c: &Ctx, n: usize) -> u32 {
    if n < 4 {
        c.r[4 + n] as u32
    } else {
        c.mem.read_u32((c.r[29] as u32).wrapping_add(4 * n as u32))
    }
}

/// A 64-bit argument passed in the register pair starting at `n` (even).
fn arg64(c: &Ctx, n: usize) -> u64 {
    (u64::from(arg(c, n)) << 32) | u64::from(arg(c, n + 1))
}

fn ret(c: &mut Ctx, v: u32) {
    c.r[2] = sx32(v);
}

fn ret64(c: &mut Ctx, v: u64) {
    c.r[2] = sx32((v >> 32) as u32);
    c.r[3] = sx32(v as u32);
}

// ---------------------------------------------------------------------------
// Scheduling
// ---------------------------------------------------------------------------

impl State {
    fn me(&self) -> u32 {
        self.current.expect("no current thread")
    }

    fn best_ready(&self) -> Option<u32> {
        self.threads
            .values()
            .filter(|t| t.state == TState::Ready && t.pri > 0)
            .max_by(|a, b| a.pri.cmp(&b.pri).then(b.seq.cmp(&a.seq)))
            .map(|t| t.id)
    }

    fn make_ready(&mut self, id: u32) {
        self.seq += 1;
        let seq = self.seq;
        if let Some(t) = self.threads.get_mut(&id) {
            t.state = TState::Ready;
            t.seq = seq;
        }
    }

    fn finish(&mut self, o: Outcome) {
        if self.done.is_none() {
            self.done = Some(o);
        }
        os().cv.notify_all();
    }

    fn describe_threads(&self) -> String {
        self.threads
            .values()
            .map(|t| {
                // A switched-out thread is inside a system call: its return
                // address says which guest code made it.
                let from = t.regs.as_ref().map_or(String::new(), |r| {
                    format!(" (call at {:#010x})", (r.r[31] as u32).wrapping_sub(8))
                });
                format!("  thread {:#010x} pri {} {:?}{from}", t.id, t.pri, t.state)
            })
            .chain(self.timers.iter().map(|(k, t)| {
                format!(
                    "  timer {k:#010x} due at count {:#x} posts to {:#010x}",
                    t.at, t.mq
                )
            }))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// Largest message count a queue can have: libultra keeps it in an s32, and
/// a negative one makes the queue always full, so it never holds a message.
const MESG_COUNT_MAX: u32 = i32::MAX as u32;

/// Puts a message on a guest queue if there is room, waking the
/// highest-priority receiver. Returns false if the queue is full, or is not
/// set up (warned about once).
fn put_message(c: &mut Ctx, st: &mut State, mq: u32, msg: u32, jam: bool) -> bool {
    let valid = c.mem.read_u32(mq + mq::VALID);
    let first = c.mem.read_u32(mq + mq::FIRST);
    let count = c.mem.read_u32(mq + mq::COUNT);
    let buf = c.mem.read_u32(mq + mq::BUF);
    if count == 0 || count > MESG_COUNT_MAX || valid >= count {
        return false;
    }
    if first >= count {
        let why = format!(
            "is not set up: valid {valid}, first {first}, count {count}, buffer {buf:#010x}"
        );
        warn_bad_queue(c, st, mq, &why);
        return false;
    }
    // The slot before the first (jam) or after the last; both below
    // `count`, worked out without overflowing for any count.
    let slot = if jam {
        first.checked_sub(1).unwrap_or(count - 1)
    } else {
        ((u64::from(first) + u64::from(valid)) % u64::from(count)) as u32
    };
    let Some(at) = slot_address(c, st, mq, buf, slot) else {
        return false;
    };
    c.mem.write_u32(at, msg);
    if jam {
        c.mem.write_u32(mq + mq::FIRST, slot);
    }
    c.mem.write_u32(mq + mq::VALID, valid + 1);
    let waiter = st
        .threads
        .values()
        .filter(|t| t.state == TState::Waiting(Wait::Recv(mq)))
        .max_by_key(|t| t.pri)
        .map(|t| t.id);
    if let Some(w) = waiter {
        st.make_ready(w);
    }
    true
}

/// Takes the first message from a guest queue, waking a blocked sender.
fn take_message(c: &mut Ctx, st: &mut State, mq: u32) -> Option<u32> {
    let valid = c.mem.read_u32(mq + mq::VALID);
    if valid == 0 {
        return None;
    }
    let first = c.mem.read_u32(mq + mq::FIRST);
    let count = c.mem.read_u32(mq + mq::COUNT);
    let buf = c.mem.read_u32(mq + mq::BUF);
    // The same checks as put_message: a queue with no slots, or a first
    // slot outside them, has no message to give.
    if count == 0 || count > MESG_COUNT_MAX || first >= count {
        let why = format!(
            "is not set up: valid {valid}, first {first}, count {count}, buffer {buf:#010x}"
        );
        warn_bad_queue(c, st, mq, &why);
        return None;
    }
    let msg = c.mem.read_u32(slot_address(c, st, mq, buf, first)?);
    c.mem.write_u32(mq + mq::FIRST, (first + 1) % count);
    c.mem.write_u32(mq + mq::VALID, valid - 1);
    let waiter = st
        .threads
        .values()
        .filter(|t| t.state == TState::Waiting(Wait::Send(mq)))
        .max_by_key(|t| t.pri)
        .map(|t| t.id);
    if let Some(w) = waiter {
        st.make_ready(w);
    }
    Some(msg)
}

/// Bytes of one message slot in a queue's buffer.
const MESSAGE_BYTES: u32 = 4;

/// The address of `slot` in the queue buffer at `buf`, or none (warned
/// about once) when that word is not aligned RAM.
fn slot_address(c: &Ctx, st: &mut State, mq: u32, buf: u32, slot: u32) -> Option<u32> {
    // Wraps as the library's compiled sll and addu do.
    let at = buf.wrapping_add(slot.wrapping_mul(MESSAGE_BYTES));
    let phys = (c.mem.kseg0(at) & PHYS_MASK) as usize;
    if at.is_multiple_of(MESSAGE_BYTES) && phys + MESSAGE_BYTES as usize <= c.mem.bytes().len() {
        return Some(at);
    }
    let why = format!("has slot {slot} at {at:#010x} (buffer {buf:#010x}), outside RAM");
    warn_bad_queue(c, st, mq, &why);
    None
}

/// Warns that the queue at `mq` cannot be used, the first time only.
fn warn_bad_queue(c: &Ctx, st: &mut State, mq: u32, why: &str) {
    if st.bad_queues.insert(mq) {
        eprintln!(
            "warning: message queue {mq:#010x} {why}, called from {:#010x}",
            c.r[31] as u32
        );
    }
}

/// Posts the message registered for a system event, if any.
fn post_event(c: &mut Ctx, st: &mut State, e: u32) {
    if let Some(&(mq, msg)) = st.events.get(&e) {
        put_message(c, st, mq, msg, false);
    }
}

/// Sets the audio interface's length and status registers for games that
/// read them straight (their own `osAiGetLength`), as of now.
fn ai_regs(c: &mut Ctx, st: &mut State) {
    let (len, status) = (st.ai.length(c.clock), st.ai.status(c.clock));
    if let Some(io) = c.mem.io_mut() {
        io.regs.insert(ai_reg::LEN, len);
        io.regs.insert(ai_reg::STATUS, status);
    }
}

/// Delivers retraces and timers that are due by the current clock.
fn deliver_due(c: &mut Ctx, st: &mut State) {
    ai_regs(c, st);
    while c.clock >= st.next_vi {
        flash_ops(c, st);
        st.next_vi += TICKS_PER_FRAME;
        st.frames += 1;
        let frame = st.frames;
        apply_pokes(c, st, frame);
        write_hash(c, st, frame);
        st.devices.retrace(st.frames, st.framebuffer);
        if let Some((mq, msg, every)) = st.vi {
            if every > 0 && st.frames.is_multiple_of(u64::from(every)) {
                put_message(c, st, mq, msg, false);
            }
        }
        if st.frames >= st.frame_limit {
            st.finish(Outcome::Frames(st.frames));
        }
    }
    let due: Vec<u32> = st
        .timers
        .iter()
        .filter(|(_, t)| c.clock >= t.at)
        .map(|(&k, _)| k)
        .collect();
    for k in due {
        let t = st.timers.remove(&k).unwrap();
        put_message(c, st, t.mq, t.msg, false);
        if t.interval > 0 {
            st.timers.insert(
                k,
                Timer {
                    // libultra __osTimerInterrupt: value = interval from the count read at service time.
                    at: due_at(c.clock, t.interval),
                    ..t
                },
            );
        }
    }
}

/// Index of the Status register among the COP0 registers.
const COP0_STATUS: usize = 12;
/// `OS_IM_ALL`: every CPU and RCP interrupt line enabled, as
/// `osSetIntMask` reports it.
const OS_IM_ALL: u32 = 0x003F_FF01;
/// COP0 Status for the boot code: CU1, CU0, FR, all interrupt lines, IE.
const STATUS_BOOT: u32 = 0x3400_FF01;
/// Status.FR: 64-bit floating-point registers.
const STATUS_FR: u32 = 0x0400_0000;
/// COP0 Status a new thread starts with: CU1, all interrupt lines, IE.
const STATUS_THREAD: u32 = 0x2000_FF01;

/// Sets the clock deadline at the next retrace or timer, so a thread that
/// never blocks is still interrupted.
fn arm(c: &mut Ctx, st: &State) {
    let next_timer = st.timers.values().map(|t| t.at).min();
    c.deadline = next_timer.map_or(st.next_vi, |t| t.min(st.next_vi));
}

/// Interrupt: the clock passed the deadline during a call. Delivers what is
/// due and switches if that woke a thread of higher priority.
fn interrupt(c: &mut Ctx) {
    // Status.IE clear (inside __osDisableInt .. __osRestoreInt), or both
    // lines that carry these events masked (the RCP's, IP2, and the
    // timer's, IP7: osSetIntMask): try again on a later call.
    // shortcut: either line lets every event through; tell retraces from
    // timers if a game masks only one of them.
    if c.cop0[COP0_STATUS] & 1 == 0 {
        c.deadline = c.clock;
        return;
    }
    if os().int_mask && c.cop0[COP0_STATUS] & 0x8400 == 0 {
        c.deadline = c.clock;
        return;
    }
    let mut st = lock();
    if st.current.is_none() {
        return;
    }
    deliver_due(c, &mut st);
    let me = st.me();
    let mine = st.threads.get(&me).map_or(0, |t| t.pri);
    let higher = st
        .best_ready()
        .is_some_and(|b| b != me && st.threads[&b].pri > mine);
    if higher || st.done.is_some() {
        st = reschedule(c, st);
    }
    arm(c, &st);
}

/// Runs the best ready thread. Returns once the calling thread holds the
/// baton again (immediately if it is still the best). A thread that is
/// dead does not come back.
fn reschedule(c: &mut Ctx, mut st: MutexGuard<'static, State>) -> MutexGuard<'static, State> {
    let me = st.me();
    loop {
        if st.done.is_some() {
            st.halted = true;
            os().cv.notify_all();
            park(st);
        }
        deliver_due(c, &mut st);
        if st.done.is_some() {
            continue;
        }
        let Some(best) = st.best_ready() else {
            // Everyone waits: jump to the next event.
            let next_timer = st.timers.values().map(|t| t.at).min();
            let next = next_timer.map_or(st.next_vi, |t| t.min(st.next_vi));
            if st.vi.is_none() && next_timer.is_none() {
                let d = st.describe_threads();
                st.finish(Outcome::Deadlock(d));
                continue;
            }
            c.clock = c.clock.max(next);
            continue;
        };
        if best == me {
            arm(c, &st);
            return st;
        }
        // Hand over.
        let mine = st.threads.get(&me).map(|t| t.state);
        if let Some(t) = st.threads.get_mut(&me) {
            t.regs = Some(Regs::save(c));
        }
        st.current = Some(best);
        let spawn = !st.threads[&best].spawned;
        if spawn {
            st.threads.get_mut(&best).unwrap().spawned = true;
            let generation = st.threads[&best].generation;
            spawn_thread(best, generation);
        }
        st.threads[&best].cv.notify_one();
        if mine == Some(TState::Dead) {
            // The main thread watches for the boot thread ending: only a
            // thread's end can change that, so other switches wake no one
            // else. A finished thread never runs guest code again.
            os().cv.notify_all();
            park(st);
        }
        st = wait_turn(st, me);
        if !still_mine(&st, me) {
            // Replaced by a new thread in the same memory: retire.
            park(st);
        }
        if let Some(regs) = st.threads.get_mut(&me).and_then(|t| t.regs.take()) {
            regs.load(c);
        }
        arm(c, &st);
        return st;
    }
}

/// Waits forever: the run is over and the main thread is reporting.
fn park(mut st: MutexGuard<'static, State>) -> ! {
    // A panic on another guest thread poisons the lock; keep waiting so
    // that panic is the one reported.
    let never = Condvar::new();
    loop {
        st = never.wait(st).unwrap_or_else(|e| e.into_inner());
    }
}

/// Waits until thread `id` has the CPU. A thread replaced by a new one in
/// the same memory is never woken here, and retires anyway.
fn wait_turn(st: MutexGuard<'static, State>, id: u32) -> MutexGuard<'static, State> {
    let Some(cv) = st.threads.get(&id).map(|t| t.cv.clone()) else {
        park(st)
    };
    cv.wait_while(st, |s| s.current != Some(id) || s.done.is_some())
        .unwrap_or_else(|e| e.into_inner())
}

/// Host stack of each guest thread: guest calls, recursion included, run
/// as host calls on it, so it must hold the deepest call chain a game makes.
const GUEST_STACK_BYTES: usize = 256 << 20;

fn spawn_thread(id: u32, generation: u64) {
    let run = os();
    std::thread::Builder::new()
        .name(format!("guest-{id:08x}"))
        .stack_size(GUEST_STACK_BYTES)
        .spawn(move || {
            MINE.set(Some(run));
            GENERATION.with(|g| g.set(generation));
            let st = lock();
            let st = wait_turn(st, id);
            if !still_mine(&st, id) {
                park(st);
            }
            let c = shared_ctx();
            let (entry, arg, sp) = {
                let t = &st.threads[&id];
                (t.entry, t.arg, t.sp)
            };
            c.r = [0; 32];
            c.r[4] = sx32(arg);
            // osCreateThread starts the stack 16 bytes below the top it is
            // given: the entry function keeps its arguments there.
            c.r[29] = sx32(sp.wrapping_sub(16));
            // The boot code runs as the boot ROM left it, with 64-bit FPU
            // registers (Status.FR set). Threads start from the context the
            // system library builds, whose Status has FR clear: doubles
            // live in even/odd register pairs.
            // A game whose library differs names its own status word.
            let status = match st.settings.thread_status {
                0 => STATUS_THREAD,
                s => s,
            };
            c.fr = id == 0 || status & STATUS_FR != 0;
            c.cop0[COP0_STATUS] = if id == 0 { STATUS_BOOT } else { status };
            drop(st);
            let r = panic::catch_unwind(AssertUnwindSafe(|| c.call(entry)));
            let mut st = lock();
            match r {
                Err(_) => {
                    st.report = crate::crash_report(c, &st.settings.names, os().positions.get());
                    let m = PANIC_MESSAGE.lock().unwrap().clone();
                    st.finish(Outcome::Panic(m));
                }
                Ok(()) => {
                    if let Some(t) = st.threads.get_mut(&id) {
                        t.state = TState::Dead;
                    }
                    let _st = reschedule(c, st);
                }
            }
        })
        .expect("spawning a guest thread");
}

// ---------------------------------------------------------------------------
// Run
// ---------------------------------------------------------------------------

/// Runs `entry` as the boot thread until the frame limit, a panic or a
/// deadlock. `ctx` must stay alive and untouched until this returns.
pub fn run(
    ctx: &mut Ctx,
    entry: u32,
    rom: Arc<[u8]>,
    frame_limit: u64,
    devices: Box<dyn Devices>,
    save: Save,
    settings: Settings,
) -> (Outcome, String, u64) {
    ctx.on_deadline = Some(interrupt);
    ctx.cop0[COP0_STATUS] = STATUS_BOOT;
    ctx.deadline = TICKS_PER_FRAME;
    // Never freed: a stopped run's parked threads keep waiting on its lock.
    let int_mask = settings.int_mask;
    let this: &'static Os = Box::leak(Box::new(Os {
        state: Mutex::new(State {
            current: Some(0),
            next_vi: TICKS_PER_FRAME,
            ..State::new(rom, devices, save, settings, frame_limit)
        }),
        cv: Condvar::new(),
        ctx: AtomicPtr::new(ctx as *mut Ctx),
        int_mask,
        positions: Default::default(),
    }));
    MINE.set(Some(this));
    LAST.store(this as *const Os as *mut Os, Ordering::Release);
    // The boot code runs on its own host thread like every guest thread,
    // as thread 0 at the highest priority.
    lock().threads.insert(
        0,
        Thread {
            id: 0,
            pri: i32::MAX,
            state: TState::Ready,
            entry,
            arg: 0,
            sp: ctx.r[29] as u32,
            spawned: true,
            regs: None,
            seq: 0,
            generation: 0,
            cv: Arc::default(),
        },
    );
    spawn_thread(0, 0);
    let mut st = lock();
    let mut seen = u64::MAX;
    loop {
        let (g, wait) = os()
            .cv
            .wait_timeout_while(st, HANG_WALL, |s| s.done.is_none() && !boot_returned(s))
            .unwrap_or_else(|e| e.into_inner());
        st = g;
        if !wait.timed_out() {
            break;
        }
        if st.frames == seen {
            // SAFETY: none. The guest thread is still running and may write
            // registers while this reads them: a data race on plain
            // integers, accepted because the values only go into a report
            // printed just before the process exits. The call trace itself
            // is not written by a loop that makes no calls.
            // shortcut: racy read for diagnostics; make the trace atomic if this report is ever trusted for more.
            let c: &Ctx = unsafe { &*os().ctx.load(Ordering::Acquire) };
            let d = format!(
                "{}\nthe running thread is {:?}\n{}",
                st.describe_threads(),
                st.current,
                crate::crash_report(c, &st.settings.names, os().positions.get())
            );
            st.done = Some(Outcome::Hang(d));
            break;
        }
        seen = st.frames;
    }
    let outcome = st.done.clone().unwrap_or(Outcome::Returned);
    let report = std::mem::take(&mut st.report);
    (outcome, report, st.frames)
}

fn boot_returned(s: &State) -> bool {
    s.threads.get(&0).is_some_and(|t| t.state == TState::Dead)
        && s.threads.values().all(|t| t.state == TState::Dead)
}

/// What a run did, for its report.
pub struct Summary {
    /// Video retraces run.
    pub frames: u64,
    /// The cartridge DMA requests seen, each once, ordered by the latest
    /// request that made it.
    pub dma: Vec<Dma>,
    /// The same copies ordered by the first request that made each one:
    /// the closest to the order the game asked for them in.
    pub dma_by_first: Vec<Dma>,
    /// Cartridge DMA requests made, repeats included.
    pub dma_count: u64,
    /// The guest threads and their states.
    pub threads: String,
    /// The devices' own report.
    pub devices: String,
}

/// The DMA log and frame count after a run, for reports.
pub fn summary() -> Summary {
    let mut st = lock();
    Summary {
        frames: st.frames,
        dma: st.dma_copies(),
        dma_by_first: st.dma_copies_by_first(),
        dma_count: st.dma_count,
        threads: st.describe_threads(),
        devices: st.devices.summary(),
    }
}

// ---------------------------------------------------------------------------
// Replacements. Each is a `fn(&mut Ctx)` installed over the game's routine.
// ---------------------------------------------------------------------------

fn os_create_thread(c: &mut Ctx) {
    let (t, id, entry, a, sp, pri) = (
        arg(c, 0),
        arg(c, 1),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5) as i32,
    );
    c.mem.write_u32(t + thread::PRIORITY, pri as u32);
    c.mem.write_u32(t + thread::ID, id);
    let mut st = lock();
    st.seq += 1;
    let generation = st.seq;
    st.threads.insert(
        t,
        Thread {
            id: t,
            pri,
            state: TState::Stopped,
            entry,
            arg: a,
            sp,
            spawned: false,
            regs: None,
            seq: 0,
            generation,
            cv: Arc::default(),
        },
    );
}

fn os_start_thread(c: &mut Ctx) {
    let t = arg(c, 0);
    let mut st = lock();
    if st
        .threads
        .get(&t)
        .is_some_and(|x| x.state == TState::Stopped)
    {
        st.make_ready(t);
    }
    // The boot thread gives way for good once a thread is started.
    if st.me() == 0 {
        st.threads.get_mut(&0).unwrap().state = TState::Dead;
    }
    let _st = reschedule(c, st);
}

fn os_stop_thread(c: &mut Ctx) {
    let mut st = lock();
    let t = match arg(c, 0) {
        0 => st.me(),
        t => t,
    };
    if let Some(x) = st.threads.get_mut(&t) {
        x.state = TState::Stopped;
    }
    let _st = reschedule(c, st);
}

fn os_destroy_thread(c: &mut Ctx) {
    let mut st = lock();
    let t = match arg(c, 0) {
        0 => st.me(),
        t => t,
    };
    if let Some(x) = st.threads.get_mut(&t) {
        x.state = TState::Dead;
    }
    let _st = reschedule(c, st);
}

fn os_set_thread_pri(c: &mut Ctx) {
    let mut st = lock();
    let t = match arg(c, 0) {
        0 => st.me(),
        t => t,
    };
    let pri = arg(c, 1) as i32;
    if let Some(x) = st.threads.get_mut(&t) {
        x.pri = pri;
    }
    if t != 0 {
        c.mem.write_u32(t + thread::PRIORITY, pri as u32);
    }
    let _st = reschedule(c, st);
}

fn os_get_thread_pri(c: &mut Ctx) {
    let st = lock();
    let t = match arg(c, 0) {
        0 => st.me(),
        t => t,
    };
    let p = st.threads.get(&t).map_or(0, |x| x.pri);
    drop(st);
    ret(c, p as u32);
}

fn os_get_thread_id(c: &mut Ctx) {
    let st = lock();
    let t = match arg(c, 0) {
        0 => st.me(),
        t => t,
    };
    drop(st);
    let id = if t == 0 {
        0
    } else {
        c.mem.read_u32(t + thread::ID)
    };
    ret(c, id);
}

fn os_yield_thread(c: &mut Ctx) {
    let mut st = lock();
    let me = st.me();
    st.make_ready(me);
    let _st = reschedule(c, st);
}

fn os_create_mesg_queue(c: &mut Ctx) {
    let (mq, buf, count) = (arg(c, 0), arg(c, 1), arg(c, 2));
    c.mem.write_u32(mq + mq::EMPTY_QUEUE, 0);
    c.mem.write_u32(mq + mq::FULL_QUEUE, 0);
    c.mem.write_u32(mq + mq::VALID, 0);
    c.mem.write_u32(mq + mq::FIRST, 0);
    c.mem.write_u32(mq + mq::COUNT, count);
    c.mem.write_u32(mq + mq::BUF, buf);
}

fn send(c: &mut Ctx, jam: bool) {
    let (mq, msg, block) = (arg(c, 0), arg(c, 1), arg(c, 2) != 0);
    let mut st = lock();
    loop {
        if put_message(c, &mut st, mq, msg, jam) {
            st = reschedule(c, st);
            drop(st);
            ret(c, 0);
            return;
        }
        if !block {
            drop(st);
            ret(c, u32::MAX);
            return;
        }
        let me = st.me();
        st.threads.get_mut(&me).unwrap().state = TState::Waiting(Wait::Send(mq));
        st = reschedule(c, st);
    }
}

fn os_send_mesg(c: &mut Ctx) {
    send(c, false);
}

fn os_jam_mesg(c: &mut Ctx) {
    send(c, true);
}

fn os_recv_mesg(c: &mut Ctx) {
    let (mq, out, block) = (arg(c, 0), arg(c, 1), arg(c, 2) != 0);
    let mut st = lock();
    loop {
        deliver_due(c, &mut st);
        if let Some(m) = take_message(c, &mut st, mq) {
            if out != 0 {
                c.mem.write_u32(out, m);
            }
            st = reschedule(c, st);
            drop(st);
            ret(c, 0);
            return;
        }
        if !block {
            drop(st);
            ret(c, u32::MAX);
            return;
        }
        let me = st.me();
        if me == 0 {
            // The boot code waiting before any thread exists: let time pass.
            c.clock = c.clock.max(st.next_vi);
            continue;
        }
        st.threads.get_mut(&me).unwrap().state = TState::Waiting(Wait::Recv(mq));
        st = reschedule(c, st);
    }
}

fn os_set_event_mesg(c: &mut Ctx) {
    let (e, mq, msg) = (arg(c, 0), arg(c, 1), arg(c, 2));
    lock().events.insert(e, (mq, msg));
}

fn os_vi_set_event(c: &mut Ctx) {
    let (mq, msg, every) = (arg(c, 0), arg(c, 1), arg(c, 2));
    lock().vi = Some((mq, msg, every));
}

fn os_vi_swap_buffer(c: &mut Ctx) {
    let fb = arg(c, 0);
    let mut st = lock();
    st.framebuffer = fb;
    let frame = st.frames;
    st.devices.swap_buffer(c, frame, fb);
}

fn os_vi_get_framebuffer(c: &mut Ctx) {
    let fb = lock().framebuffer;
    ret(c, fb);
}

fn os_get_time(c: &mut Ctx) {
    let t = c.clock.wrapping_add(lock().time_offset);
    ret64(c, t);
}

/// Sets only what `osGetTime` reads, as the library does: rewinding the
/// clock itself would stop retraces and timers until it caught up again.
fn os_set_time(c: &mut Ctx) {
    let offset = arg64(c, 0).wrapping_sub(c.clock);
    lock().time_offset = offset;
}

fn os_get_count(c: &mut Ctx) {
    let t = c.clock as u32;
    ret(c, t);
}

/// The clock count `after` ticks past `now`. The library counts a timer's
/// time relative to now, so one too far off for the 64-bit count simply
/// never comes due: saturate rather than wrap to a time already past.
fn due_at(now: u64, after: u64) -> u64 {
    now.saturating_add(after)
}

fn os_set_timer(c: &mut Ctx) {
    let t = arg(c, 0);
    let countdown = arg64(c, 2);
    let interval = arg64(c, 4);
    let (mq, msg) = (arg(c, 6), arg(c, 7));
    let first = if countdown > 0 { countdown } else { interval };
    // The OSTimer as the system library fills it (no list links: the host
    // keeps the timers).
    c.mem.write_u32(t + timer::NEXT, 0);
    c.mem.write_u32(t + timer::PREV, 0);
    c.mem.write_u64(t + timer::INTERVAL, interval);
    c.mem.write_u64(t + timer::VALUE, first);
    c.mem.write_u32(t + timer::MQ, mq);
    c.mem.write_u32(t + timer::MSG, msg);
    let at = due_at(c.clock, first);
    lock().timers.insert(
        t,
        Timer {
            at,
            interval,
            mq,
            msg,
        },
    );
    ret(c, 0);
}

fn os_stop_timer(c: &mut Ctx) {
    let t = arg(c, 0);
    let had = lock().timers.remove(&t).is_some();
    ret(c, if had { 0 } else { u32::MAX });
}

/// One PI transfer of `len` bytes between RAM and device address `dev`:
/// `dir` 0 reads the device, 1 writes it. Save memory is read and written;
/// cartridge ROM is only read.
fn pi_dma(c: &mut Ctx, st: &mut State, dir: u32, dev: u32, ram: u32, len: u32) {
    let Some(off) = Save::sram_offset(dev & PHYS_MASK) else {
        if dir == 0 {
            cart_copy(c, st, dev, ram, len);
        }
        return;
    };
    flash_ops(c, st);
    let range = dma_range(c, st, ram, len);
    let (at, n) = (range.start, range.len());
    let flash = c
        .mem
        .io_mut()
        .map(|io| io.flash.mode)
        .filter(|_| flash_used(c));
    let bytes = c.mem.bytes_mut();
    match (flash, dir) {
        (None, 0) => st.save.read(off, &mut bytes[at..at + n]),
        (None, _) => st.save.write(off, &bytes[at..at + n]),
        // Flash reads its array at twice the bus offset.
        (Some(flash_mode::READ), 0) => st.save.read(off * 2, &mut bytes[at..at + n]),
        (Some(flash_mode::ID), 0) => {
            for k in 0..n {
                bytes[at + k] = Flash::ID[k % 8];
            }
        }
        (Some(flash_mode::PAGE_BUFFER), 1) => {
            let k = n.min(128);
            st.flash_page[..k].copy_from_slice(&bytes[at..at + k]);
        }
        _ => {}
    }
}

fn flash_used(c: &mut Ctx) -> bool {
    c.mem.io_mut().is_some_and(|io| io.flash.used)
}

/// Applies the erases and page writes a flash chip was told to do.
fn flash_ops(c: &mut Ctx, st: &mut State) {
    let Some(io) = c.mem.io_mut() else { return };
    for op in std::mem::take(&mut io.flash.ops) {
        match op {
            FlashOp::Erase { offset, len } => st.save.write(offset, &vec![0xFF; len]),
            FlashOp::Program { offset } => st.save.write(offset, &st.flash_page.clone()),
        }
    }
}

/// The part of the RAM range `ram`, `len` bytes, that lies in RAM. A guest
/// DMA that runs past the end moves only what fits (warned about once).
fn dma_range(c: &Ctx, st: &mut State, ram: u32, len: u32) -> std::ops::Range<usize> {
    let size = c.mem.bytes().len();
    let at = ((ram & PHYS_MASK) as usize).min(size);
    let n = (len as usize).min(size - at);
    if n < len as usize && !st.warned_dma_past_ram {
        st.warned_dma_past_ram = true;
        eprintln!(
            "warning: DMA to {ram:#010x}+{len:#x} runs past RAM: moving {n:#x} bytes, called from {:#010x}",
            c.r[31] as u32
        );
    }
    at..at + n
}

/// Copies `len` bytes of cartridge space at PI address `dev` into RAM.
fn cart_copy(c: &mut Ctx, st: &mut State, dev: u32, ram: u32, len: u32) {
    let off = (dev & 0x0FFF_FFFF) as usize;
    let range = dma_range(c, st, ram, len);
    let n = range.len();
    let bytes = &mut c.mem.bytes_mut()[range];
    // Past the end of the ROM reads as zeros.
    let rom = st.rom.get(off..).unwrap_or_default();
    let have = rom.len().min(n);
    bytes[..have].copy_from_slice(&rom[..have]);
    bytes[have..].fill(0);
    st.log_dma((off as u32, ram, len));
    c.overlay_loaded(off as u32, ram, n as u32);
}

fn os_pi_start_dma(c: &mut Ctx) {
    let (mb, dir, dev, ram, len, mq) = (
        arg(c, 0),
        arg(c, 2),
        arg(c, 3),
        arg(c, 4),
        arg(c, 5),
        arg(c, 6),
    );
    // The request is filled in as the system library does before handing
    // it on (type, priority, return queue, RAM and cartridge address,
    // size): games match the message they get back by these fields.
    const OS_MESG_TYPE_DMAREAD: u16 = 11;
    c.mem.write_u16(
        mb + io_mesg::TYPE,
        OS_MESG_TYPE_DMAREAD + u16::from(dir != 0),
    );
    c.mem.write_u8(mb + io_mesg::PRI, arg(c, 1) as u8);
    c.mem.write_u32(mb + io_mesg::RET_QUEUE, mq);
    c.mem.write_u32(mb + io_mesg::DRAM_ADDR, ram);
    c.mem.write_u32(mb + io_mesg::DEV_ADDR, dev);
    c.mem.write_u32(mb + io_mesg::SIZE, len);
    let mut st = lock();
    pi_dma(c, &mut st, dir, dev, ram, len);
    if mq != 0 {
        put_message(c, &mut st, mq, mb, false);
    }
    let _st = reschedule(c, st);
    ret(c, 0);
}

fn os_epi_start_dma(c: &mut Ctx) {
    let (handle, mb, dir) = (arg(c, 0), arg(c, 1), arg(c, 2));
    let base = c.mem.read_u32(handle + pi_handle::BASE);
    let mq = c.mem.read_u32(mb + io_mesg::RET_QUEUE);
    let ram = c.mem.read_u32(mb + io_mesg::DRAM_ADDR);
    let dev = c.mem.read_u32(mb + io_mesg::DEV_ADDR);
    let len = c.mem.read_u32(mb + io_mesg::SIZE);
    // As the system library does: the message type, and the handle.
    const OS_MESG_TYPE_EDMAREAD: u16 = 15;
    c.mem.write_u16(
        mb + io_mesg::TYPE,
        OS_MESG_TYPE_EDMAREAD + u16::from(dir != 0),
    );
    c.mem.write_u32(mb + io_mesg::PI_HANDLE, handle);
    let mut st = lock();
    // The system library ORs the handle base with the device address: a
    // handle may give the full address in either.
    pi_dma(c, &mut st, dir, base | dev, ram, len);
    if mq != 0 {
        put_message(c, &mut st, mq, mb, false);
    }
    let _st = reschedule(c, st);
    ret(c, 0);
}

fn os_pi_raw_start_dma(c: &mut Ctx) {
    let (dir, dev, ram, len) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let mut st = lock();
    pi_dma(c, &mut st, dir, dev, ram, len);
    // The PI interrupt at the end of the transfer. (The queued routines
    // leave it out: there the PI manager would take it.)
    post_event(c, &mut st, event::PI);
    drop(st);
    ret(c, 0);
}

/// osEPiRawStartDma(handle, direction, devAddr, dramAddr, size): as
/// osPiRawStartDma, with the handle's base address ORed in (see
/// `os_epi_start_dma`).
fn os_epi_raw_start_dma(c: &mut Ctx) {
    let (handle, dir, dev, ram) = (arg(c, 0), arg(c, 1), arg(c, 2), arg(c, 3));
    let len = arg(c, 4);
    let base = c.mem.read_u32(handle + pi_handle::BASE);
    let mut st = lock();
    pi_dma(c, &mut st, dir, base | dev, ram, len);
    post_event(c, &mut st, event::PI);
    drop(st);
    ret(c, 0);
}

fn os_pi_read_io(c: &mut Ctx) {
    let (dev, out) = (arg(c, 0), arg(c, 1));
    let off = (dev & 0x0FFF_FFFC) as usize;
    let st = lock();
    let w = st
        .rom
        .get(off..off + 4)
        .map_or(0, |b| u32::from_be_bytes(b.try_into().unwrap()));
    drop(st);
    c.mem.write_u32(out, w);
    ret(c, 0);
}

fn os_cart_rom_init(c: &mut Ctx) {
    // OSPiHandle: type 0 (cartridge), base address 0xB000_0000 (the DMA
    // routines keep only the low bits), and the bus timing the boot code
    // set from the ROM header (latency, page size, release, pulse).
    for k in 0..pi_handle::SIZE / 4 {
        c.mem.write_u32(CART_HANDLE + 4 * k, 0);
    }
    let h = lock()
        .rom
        .get(..4)
        .map_or([0; 4], |b| b.try_into().unwrap());
    c.mem.write_u8(CART_HANDLE + pi_handle::LATENCY, h[3]);
    c.mem
        .write_u8(CART_HANDLE + pi_handle::PAGE_SIZE, h[1] & 0x0F);
    c.mem.write_u8(CART_HANDLE + pi_handle::RELEASE, h[1] >> 4);
    c.mem.write_u8(CART_HANDLE + pi_handle::PULSE, h[2]);
    c.mem.write_u32(CART_HANDLE + pi_handle::BASE, 0xB000_0000);
    ret(c, CART_HANDLE);
}

fn write_pads(c: &mut Ctx, at: u32, pads: &[Pad; 4]) {
    for (k, p) in pads.iter().enumerate() {
        let a = at + 6 * k as u32;
        c.mem.write_u16(a, p.buttons);
        c.mem.write_u8(a + 2, p.stick_x as u8);
        c.mem.write_u8(a + 3, p.stick_y as u8);
        c.mem.write_u8(a + 4, if p.connected { 0 } else { 8 });
    }
}

fn write_status(c: &mut Ctx, at: u32, pads: &[Pad; 4], rumble: bool) {
    for (k, p) in pads.iter().enumerate() {
        let a = at + 4 * k as u32;
        c.mem.write_u16(a, if p.connected { 0x0005 } else { 0 });
        // Pak status: a Rumble Pak when the game's config asks for one, as
        // the controller itself answers (see `run_pif`).
        c.mem.write_u8(a + 2, u8::from(p.connected && rumble));
        c.mem.write_u8(a + 3, if p.connected { 0 } else { 8 });
    }
}

fn os_cont_init(c: &mut Ctx) {
    let (bits, status) = (arg(c, 1), arg(c, 2));
    let (pads, rumble) = pads_and_rumble();
    let mask = pads
        .iter()
        .enumerate()
        .filter(|(_, p)| p.connected)
        .fold(0u8, |m, (k, _)| m | 1 << k);
    c.mem.write_u8(bits, mask);
    write_status(c, status, &pads, rumble);
    ret(c, 0);
}

/// Starts a controller transfer: completes at once and posts to `mq`.
fn os_cont_start(c: &mut Ctx) {
    let mq = arg(c, 0);
    let mut st = lock();
    let msg = st
        .events
        .get(&event::SI)
        .filter(|(q, _)| *q == mq)
        .map_or(0, |&(_, m)| m);
    put_message(c, &mut st, mq, msg, false);
    let _st = reschedule(c, st);
    ret(c, 0);
}

/// The controllers now, and whether each reports a Rumble Pak.
fn pads_and_rumble() -> ([Pad; 4], bool) {
    let mut st = lock();
    (st.devices.pads(), st.settings.rumble)
}

fn os_cont_get_read_data(c: &mut Ctx) {
    let out = arg(c, 0);
    let pads = lock().devices.pads();
    write_pads(c, out, &pads);
}

/// __osSiRawStartDma(direction, buffer): moves the 64-byte command block
/// between RAM and PIF RAM, answering the commands in it on the way in, and
/// raises the serial interrupt as each transfer would.
fn os_si_raw_start_dma(c: &mut Ctx) {
    let (dir, buf) = (arg(c, 0), arg(c, 1));
    let mut st = lock();
    if dir == 1 {
        for (k, b) in st.pif.iter_mut().enumerate() {
            *b = c.mem.read_u8(buf + k as u32);
        }
        let pads = st.devices.pads();
        let st = &mut *st;
        run_pif(&mut st.pif, &pads, &mut st.save, st.settings.rumble);
    } else {
        for (k, &b) in st.pif.iter().enumerate() {
            c.mem.write_u8(buf + k as u32, b);
        }
    }
    post_event(c, &mut st, event::SI);
    let _st = reschedule(c, st);
    ret(c, 0);
}

/// Answers the controller commands in a PIF command block: per channel a
/// send length, a reply length, the command and room for the reply. No
/// pak is plugged in (unless the game's config asks for a Rumble Pak): pak
/// reads and writes answer with a bad data CRC, as an empty slot does, and
/// the status says no pak. Channel 4 is the cartridge
/// EEPROM, when the game has one (see `Save::set_eeprom`).
fn run_pif(pif: &mut [u8; 64], pads: &[Pad; 4], save: &mut Save, rumble: bool) {
    let (mut i, mut ch) = (0, 0);
    while i < 63 {
        match pif[i] {
            pif::END => break,
            pif::PAD | pif::SKIP => i += 1,
            pif::NEXT_CHANNEL => {
                ch += 1;
                i += 1;
            }
            t => {
                let (tx, rx) = ((t & 0x3F) as usize, (pif[i + 1] & 0x3F) as usize);
                let (cmd, at) = (i + 2, i + 2 + tx);
                if at + rx > 63 {
                    break;
                }
                let command = &pif[cmd..cmd + tx];
                let reply = if ch == 4 && !save.eeprom().is_empty() {
                    eeprom_reply(save, command)
                } else {
                    let pad = pads.get(ch).filter(|p| p.connected);
                    pad.and_then(|p| controller_reply(p, rumble, command))
                };
                match reply {
                    Some(r) => {
                        let n = r.len().min(rx);
                        pif[at..at + n].copy_from_slice(&r[..n]);
                    }
                    None => pif[i + 1] |= pif::NO_REPLY,
                }
                i = at + rx;
                ch += 1;
            }
        }
    }
    pif[63] = 0;
}

/// The cartridge EEPROM's reply to `command` (the bytes sent, command
/// first): status (16 Kbit or 4 Kbit), or reading or writing one 8-byte
/// block. The block number is only sent when there are two bytes out; a
/// shorter command reads or writes nothing.
fn eeprom_reply(save: &mut Save, command: &[u8]) -> Option<Vec<u8>> {
    let eeprom = save.eeprom().len();
    let block = command.get(1).map(|&b| usize::from(b) * 8);
    match (command.first().copied()?, block) {
        (pif::STATUS | pif::RESET, _) => {
            Some(vec![0x00, if eeprom > 512 { 0xC0 } else { 0x80 }, 0x00])
        }
        (pif::EEPROM_READ, Some(block)) if block + 8 <= eeprom => {
            Some(save.eeprom()[block..block + 8].to_vec())
        }
        (pif::EEPROM_WRITE, Some(block)) if block + 8 <= eeprom && command.len() >= 10 => {
            save.eeprom_write(block, &command[2..10]);
            Some(vec![0x00])
        }
        _ => None,
    }
}

/// The reply of the connected controller `pad` to `command` (the bytes
/// sent, command first), with a Rumble Pak plugged in when `rumble`.
fn controller_reply(pad: &Pad, rumble: bool, command: &[u8]) -> Option<Vec<u8>> {
    match command.first().copied()? {
        pif::STATUS | pif::RESET => Some(vec![0x05, 0x00, u8::from(rumble)]),
        pif::READ_BUTTONS => Some(vec![
            (pad.buttons >> 8) as u8,
            pad.buttons as u8,
            pad.stick_x as u8,
            pad.stick_y as u8,
        ]),
        // A Rumble Pak answers 0x80 from its ID area (0x8000) and takes
        // motor writes at 0xC000.
        // shortcut: the motor itself is not passed to the host's controller.
        pif::PAK_READ if rumble && command.len() >= 3 => {
            let addr = (u16::from(command[1]) << 8) & 0xF000;
            let data = vec![if addr == 0x8000 { 0x80 } else { 0 }; 32];
            let crc = pak_crc(&data);
            Some([data, vec![crc]].concat())
        }
        pif::PAK_WRITE if rumble && command.len() >= 35 => Some(vec![pak_crc(&command[3..35])]),
        // No pak: the check byte is the complement of the data's.
        pif::PAK_READ => Some([vec![0; 32], vec![0xFF]].concat()),
        pif::PAK_WRITE => Some(vec![0xFF]),
        _ => None,
    }
}

/// The check byte a controller pak sends after 32 bytes of data (CRC-8,
/// polynomial 0x85, as the system library works it out).
fn pak_crc(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for i in 0..=data.len() {
        for bit in (0..8).rev() {
            let tap = if crc & 0x80 != 0 { 0x85 } else { 0 };
            crc <<= 1;
            if data.get(i).is_some_and(|b| b >> bit & 1 != 0) {
                crc |= 1;
            }
            crc ^= tap;
        }
    }
    crc
}

fn os_cont_get_query(c: &mut Ctx) {
    let out = arg(c, 0);
    let (pads, rumble) = pads_and_rumble();
    write_status(c, out, &pads, rumble);
}

fn os_sp_task_start_go(c: &mut Ctx) {
    let task = arg(c, 0);
    let kind = c.mem.read_u32(task);
    let mut st = lock();
    st.devices.rsp_task(c, task);
    // The task is done at once here, but it reports done a little later,
    // as on the console: games send requests about a running task (which
    // frame buffer it fills) after starting it.
    // shortcut: one fixed time for every task, not its real length.
    let at = c.clock + TASK_TICKS;
    if kind == crate::media::TASK_GFX {
        post_event_at(c, &mut st, event::SP, at, event_timer::GFX_SP);
        // Graphics tasks also finish on the RDP.
        post_event_at(c, &mut st, event::DP, at + 1, event_timer::GFX_DP);
    } else {
        post_event_at(c, &mut st, event::SP, at, event_timer::TASK_SP);
    }
    let _st = reschedule(c, st);
}

/// How long an RSP task takes to report done, in COUNT ticks (1 ms).
const TASK_TICKS: u64 = COUNT_HZ / 1000;

/// Posts the message registered for event `e` at clock `at`, as a timer
/// under `key`, one of [`event_timer`].
fn post_event_at(c: &mut Ctx, st: &mut State, e: u32, at: u64, key: u32) {
    if let Some(&(mq, msg)) = st.events.get(&e) {
        st.timers.insert(
            key,
            Timer {
                at,
                interval: 0,
                mq,
                msg,
            },
        );
        arm(c, st);
    }
}

fn os_ai_set_next_buffer(c: &mut Ctx) {
    let (addr, len) = (arg(c, 0), arg(c, 1));
    let mut st = lock();
    // Both slots taken: refused, as the system library does, so at most one
    // buffer waits to start (and one AI event is pending).
    if st.ai.status(c.clock) >> 31 != 0 {
        drop(st);
        ret(c, u32::MAX);
        return;
    }
    // The AI interrupt comes as the buffer starts playing, which frees its
    // slot for the next one.
    match st.ai.push(c.clock, len) {
        Some(at) if at > c.clock => post_event_at(c, &mut st, event::AI, at, event_timer::AI),
        Some(_) => post_event(c, &mut st, event::AI),
        None => {}
    }
    ai_regs(c, &mut st);
    st.devices.audio(c, addr, len);
    ret(c, 0);
}

fn os_ai_get_length(c: &mut Ctx) {
    let n = lock().ai.length(c.clock);
    ret(c, n);
}

fn os_ai_get_status(c: &mut Ctx) {
    let n = lock().ai.status(c.clock);
    ret(c, n);
}

fn os_ai_set_frequency(c: &mut Ctx) {
    let f = arg(c, 0);
    let mut st = lock();
    st.ai.rate = u64::from(f);
    st.devices.audio_rate(f);
    ret(c, f);
}

/// A debug print routine (`printf`-style: format string, then arguments
/// the usual way): the text goes to the console, as a development kit
/// would show it.
fn debug_print(c: &mut Ctx) {
    let text = format_guest(c, arg(c, 0), 1);
    for line in text.lines().filter(|l| !l.trim().is_empty()) {
        eprintln!("game: {line}");
    }
}

fn ret_zero(c: &mut Ctx) {
    ret(c, 0);
}

fn nothing(_: &mut Ctx) {}

/// SP_STATUS with HALT set: every task is done at once here, so the RSP is
/// always idle, and a game that waits for HALT goes on.
fn os_sp_get_status(c: &mut Ctx) {
    ret(c, 1);
}

/// New code is in place: functions of code the game wrote itself are
/// checked against RAM again at their next call.
fn os_inval_icache(c: &mut Ctx) {
    let (ram, len) = (arg(c, 0), arg(c, 1));
    c.code_written(ram, len);
}

/// osSetIntMask: the CPU interrupt lines go into the running thread's
/// Status (bits 8 to 15), as on the console, so a game that masks them
/// around a list walk is not interrupted there (see `interrupt`). Returns
/// the mask before.
fn os_set_int_mask(c: &mut Ctx) {
    if !os().int_mask {
        ret(c, OS_IM_ALL);
        return;
    }
    let mut st = lock();
    let new = arg(c, 0);
    let status = c.cop0[COP0_STATUS];
    let old = 1 | (status & 0xFF00) | (st.rcp_mask << 16);
    st.rcp_mask = (new >> 16) & RCP_MASK_ALL;
    drop(st);
    c.cop0[COP0_STATUS] = (status & !0xFF00) | (new & 0xFF00);
    ret(c, old);
}

/// System library routines replaced by the host, by their usual names.
pub const HOOKS: &[(&str, GuestFn)] = &[
    ("osInitialize", nothing),
    // Debug text: the system library's own, or a game's (named
    // `debug_print` in the per-game config).
    ("osSyncPrintf", debug_print),
    ("debug_print", debug_print),
    ("osCreateThread", os_create_thread),
    ("osStartThread", os_start_thread),
    ("osStopThread", os_stop_thread),
    ("osDestroyThread", os_destroy_thread),
    ("osSetThreadPri", os_set_thread_pri),
    ("osGetThreadPri", os_get_thread_pri),
    ("osGetThreadId", os_get_thread_id),
    ("osYieldThread", os_yield_thread),
    ("osCreateMesgQueue", os_create_mesg_queue),
    ("osSendMesg", os_send_mesg),
    ("osJamMesg", os_jam_mesg),
    ("osRecvMesg", os_recv_mesg),
    ("osSetEventMesg", os_set_event_mesg),
    ("osGetTime", os_get_time),
    ("osSetTime", os_set_time),
    ("osGetCount", os_get_count),
    ("osSetTimer", os_set_timer),
    ("osStopTimer", os_stop_timer),
    ("osSetIntMask", os_set_int_mask),
    ("osCreateViManager", nothing),
    ("osViSetMode", nothing),
    ("osViSetEvent", os_vi_set_event),
    ("osViBlack", nothing),
    ("osViSetSpecialFeatures", nothing),
    ("osViSetXScale", nothing),
    ("osViSetYScale", nothing),
    ("osViRepeatLine", nothing),
    ("osViSwapBuffer", os_vi_swap_buffer),
    ("osViGetCurrentFramebuffer", os_vi_get_framebuffer),
    ("osViGetNextFramebuffer", os_vi_get_framebuffer),
    ("osCreatePiManager", nothing),
    ("osPiStartDma", os_pi_start_dma),
    ("osEPiStartDma", os_epi_start_dma),
    ("osPiRawStartDma", os_pi_raw_start_dma),
    ("osEPiRawStartDma", os_epi_raw_start_dma),
    ("osPiReadIo", os_pi_read_io),
    ("osPiGetStatus", ret_zero),
    ("osCartRomInit", os_cart_rom_init),
    ("osContInit", os_cont_init),
    ("osContStartReadData", os_cont_start),
    ("osContStartQuery", os_cont_start),
    ("osContGetReadData", os_cont_get_read_data),
    ("osContGetQuery", os_cont_get_query),
    ("__osSiRawStartDma", os_si_raw_start_dma),
    ("osSpTaskLoad", nothing),
    ("osSpTaskStartGo", os_sp_task_start_go),
    ("osSpTaskYield", nothing),
    ("osSpTaskYielded", ret_zero),
    ("osDpSetStatus", nothing),
    ("osDpGetStatus", ret_zero),
    ("__osSpGetStatus", os_sp_get_status),
    ("osAiSetFrequency", os_ai_set_frequency),
    ("osAiSetNextBuffer", os_ai_set_next_buffer),
    ("osAiGetLength", os_ai_get_length),
    ("osAiGetStatus", os_ai_get_status),
    ("osInvalDCache", nothing),
    ("osInvalICache", os_inval_icache),
    ("osWritebackDCache", nothing),
    ("osWritebackDCacheAll", nothing),
    // osMapTLB and osUnmapTLBAll are not replaced: the game's own code
    // writes the TLB, which the runtime keeps (`Ctx::tlb`).
];

/// Config name of a game's own TLB refill routine: not replaced, but run
/// for addresses no TLB page maps (see `Ctx::tlb_miss`).
pub const TLB_REFILL: &str = "tlb_refill";

/// Installs the replacements over the routines found in `addrs`
/// (role name and guest address). A name may come more than once: a game can
/// link a library routine into two segments. Config values among them
/// (`thread_status`, `int_mask`, `rumble`) go into `settings`, for [`run`].
/// Returns the names installed.
pub fn install<'a>(
    ctx: &mut Ctx,
    addrs: impl IntoIterator<Item = (&'a String, &'a u32)>,
    settings: &mut Settings,
) -> Vec<String> {
    let mut done = Vec::new();
    for (name, &a) in addrs {
        if let Some((_, f)) = HOOKS.iter().find(|(h, _)| h == name) {
            ctx.set_override(a, *f);
            done.push(name.clone());
        } else if name == TLB_REFILL {
            ctx.tlb_refill = a;
            done.push(name.clone());
        } else if name == "thread_status" {
            settings.thread_status = a;
            done.push(name.clone());
        } else if name == "int_mask" {
            settings.int_mask = a != 0;
            done.push(name.clone());
        } else if name == "rumble" {
            settings.rumble = a != 0;
            done.push(name.clone());
        }
    }
    done
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn audio_buffers_play_out_on_the_guest_clock() {
        let mut ai = Ai {
            rate: 32000,
            ..Ai::default()
        };
        // Two frames of sound (533 samples, 4 bytes each) queued at once.
        ai.push(0, 2132);
        ai.push(0, 2132);
        assert_eq!(ai.status(0), 3 << 30);
        assert_eq!(ai.length(0), 2128);
        // Halfway through the first buffer.
        let half = 533 / 2 * COUNT_HZ / 32000;
        assert!(ai.length(half).abs_diff(1064) <= 8);
        // The first has played; the second is playing.
        let one = 533 * COUNT_HZ / 32000 + 1;
        assert_eq!(ai.status(one), 1 << 30);
        assert!(ai.length(one) >= 2120);
        // All played: empty and idle.
        assert_eq!((ai.length(3 * one), ai.status(3 * one)), (0, 0));
    }

    #[test]
    fn the_interrupt_mask_goes_into_status_and_holds_back_interrupts() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        enter(idle_state(), &mut c);
        c.cop0[COP0_STATUS] = STATUS_THREAD;
        // Without the config name nothing is masked.
        c.r[4] = 1;
        os_set_int_mask(&mut c);
        assert_eq!(c.cop0[COP0_STATUS], STATUS_THREAD);
        let mut st = idle_state();
        st.settings.int_mask = true;
        enter(st, &mut c);
        c.r[4] = 1; // OS_IM_NONE
        os_set_int_mask(&mut c);
        assert_eq!(c.r[2] as u32, OS_IM_ALL, "the mask before");
        assert_eq!(c.cop0[COP0_STATUS] & 0xFF00, 0);
        // Masked: an interrupt due now waits for a later call.
        c.clock = 100;
        interrupt(&mut c);
        assert_eq!(c.deadline, 100);
        // Restoring the old mask brings the lines back.
        c.r[4] = u64::from(OS_IM_ALL);
        os_set_int_mask(&mut c);
        assert_eq!(c.cop0[COP0_STATUS], STATUS_THREAD);
        assert_eq!(c.r[2] as u32, 1);
    }

    /// Makes `st` the run of this test's thread, with `c` its context.
    fn enter(st: State, c: &mut Ctx) {
        let int_mask = st.settings.int_mask;
        let run: &'static Os = Box::leak(Box::new(Os {
            state: Mutex::new(st),
            cv: Condvar::new(),
            ctx: AtomicPtr::new(c as *mut Ctx),
            int_mask,
            positions: Default::default(),
        }));
        MINE.set(Some(run));
    }

    /// Makes a run set up with `settings`, with nothing running, the run of
    /// this test's thread, with `c` its context.
    pub(crate) fn enter_settings(settings: Settings, c: &mut Ctx) {
        enter(
            State {
                settings,
                ..idle_state()
            },
            c,
        );
    }

    #[test]
    fn each_run_keeps_its_own_window_and_names() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let first = Settings {
            window: true,
            names: BTreeMap::from([(0x8000_1000, "first".to_string())]),
            ..Settings::default()
        };
        enter_settings(first, &mut c);
        assert!(plays_in_window());
        assert_eq!(lock().settings.names[&0x8000_1000], "first");
        enter_settings(Settings::default(), &mut c);
        assert!(!plays_in_window());
        assert!(lock().settings.names.is_empty());
    }

    #[test]
    fn a_runs_settings_come_from_its_config_and_start_over_for_the_next_run() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let config = BTreeMap::from([
            ("thread_status".to_string(), 0x2400_FF01),
            ("int_mask".to_string(), 1),
            ("rumble".to_string(), 1),
        ]);
        let mut first = Settings::default();
        assert_eq!(install(&mut c, &config, &mut first).len(), 3);
        assert_eq!(
            (first.thread_status, first.int_mask, first.rumble),
            (0x2400_FF01, true, true)
        );
        let mut next = Settings::default();
        install(&mut c, &BTreeMap::new(), &mut next);
        assert_eq!(
            (next.thread_status, next.int_mask, next.rumble),
            (0, false, false)
        );
    }

    #[test]
    fn the_rcp_mask_is_kept_per_run() {
        const RCP_NONE: u32 = 0x0000_FF01;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        st.settings.int_mask = true;
        enter(st, &mut c);
        c.cop0[COP0_STATUS] = STATUS_THREAD;
        c.r[4] = RCP_NONE as u64;
        os_set_int_mask(&mut c);
        assert_eq!(lock().rcp_mask, 0, "this run masked every RCP line");
        // A new run starts with every RCP line enabled.
        let mut st = idle_state();
        st.settings.int_mask = true;
        enter(st, &mut c);
        c.r[4] = RCP_NONE as u64;
        os_set_int_mask(&mut c);
        assert_eq!(c.r[2] as u32 >> 16, RCP_MASK_ALL, "the mask before");
    }

    #[test]
    fn rumble_is_reported_only_when_the_run_has_it() {
        let mut pads = [Pad::default(); 4];
        pads[0].connected = true;
        // Channel 0: status (1 out, 3 back).
        let status = |rumble: bool| {
            let mut pif = [0u8; 64];
            pif[..6].copy_from_slice(&[1, 3, 0x00, 0xFF, 0xFF, 0xFF]);
            pif[6] = 0xFE;
            run_pif(&mut pif, &pads, &mut Save::in_memory(), rumble);
            pif[3..6].to_vec()
        };
        assert_eq!(status(false), [0x05, 0x00, 0]);
        assert_eq!(status(true), [0x05, 0x00, 1]);
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        write_status(&mut c, 0x8000_0100, &pads, true);
        assert_eq!(c.mem.read_u8(0x8000_0102), 1, "pak status");
        write_status(&mut c, 0x8000_0100, &pads, false);
        assert_eq!(c.mem.read_u8(0x8000_0102), 0);
    }

    #[test]
    fn pokes_and_hash_out_are_the_runs_own() {
        let path = std::env::temp_dir().join(format!("n64rusty-hash-{}", std::process::id()));
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        st.settings.pokes = vec![Poke {
            from: 2,
            to: 3,
            addr: 0x8000_0010,
            value: 0xAB,
            bytes: 1,
        }];
        st.settings.hash_out = Some(std::io::BufWriter::new(
            std::fs::File::create(&path).unwrap(),
        ));
        apply_pokes(&mut c, &st, 1);
        assert_eq!(c.mem.read_u8(0x8000_0010), 0, "not yet");
        apply_pokes(&mut c, &st, 3);
        assert_eq!(c.mem.read_u8(0x8000_0010), 0xAB);
        write_hash(&c, &mut st, 3);
        drop(st);
        let text = std::fs::read_to_string(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(text, format!("3 {:016x}\n", ram_hash(c.mem.bytes())));
        // Another run without them writes nothing.
        let mut other = idle_state();
        let mut d = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        apply_pokes(&mut d, &other, 3);
        write_hash(&d, &mut other, 3);
        assert_eq!(d.mem.read_u8(0x8000_0010), 0);
    }

    #[test]
    fn a_repeated_dma_is_kept_once_as_its_latest_request() {
        let mut st = idle_state();
        let (a, b) = ((0x1000, 0x8010_0000, 0x100), (0x2000, 0x8020_0000, 0x100));
        st.log_dma(a);
        st.log_dma(b);
        st.log_dma(a);
        assert_eq!(st.dma_log.len(), 2, "each copy once");
        assert_eq!(st.dma_count, 3, "every request counted");
        assert_eq!(st.dma_copies(), [b, a], "the latest request last");
        assert_eq!(st.dma_copies_by_first(), [a, b], "the first request first");
    }

    #[test]
    fn channel_4_is_an_eeprom_only_when_the_game_has_one() {
        let pads = [Pad::default(); 4];
        // Four empty channels, then channel 4: status (1 out, 3 back).
        let status = |save: &mut Save| {
            let mut pif = [0u8; 64];
            pif[..10].copy_from_slice(&[0, 0, 0, 0, 1, 3, 0x00, 0xFF, 0xFF, 0xFF]);
            pif[10] = 0xFE;
            run_pif(&mut pif, &pads, save, false);
            pif
        };
        assert_eq!(status(&mut Save::in_memory())[5] & 0x80, 0x80, "no reply");
        let mut save = Save::in_memory();
        save.set_eeprom(0x800).unwrap();
        assert_eq!(status(&mut save)[7..10], [0x00, 0xC0, 0x00]);
        // Write block 3 (10 out, 1 back), then read it (2 out, 8 back).
        let mut pif = [0u8; 64];
        pif[..4].copy_from_slice(&[0, 0, 0, 0]);
        pif[4..18].copy_from_slice(&[10, 1, 0x05, 3, 1, 2, 3, 4, 5, 6, 7, 8, 0xFF, 0xFE]);
        run_pif(&mut pif, &pads, &mut save, false);
        let mut pif = [0u8; 64];
        pif[..4].copy_from_slice(&[0, 0, 0, 0]);
        pif[4..8].copy_from_slice(&[2, 8, 0x04, 3]);
        pif[16] = 0xFE;
        run_pif(&mut pif, &pads, &mut save, false);
        assert_eq!(pif[8..16], [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn ram_hash_sees_one_changed_byte() {
        let mut ram = vec![0u8; 0x1001];
        let h = ram_hash(&ram);
        assert_eq!(h, ram_hash(&ram));
        ram[0x1000] = 1;
        assert_ne!(h, ram_hash(&ram), "a short last chunk counts");
    }

    #[test]
    fn poke_scripts_parse() {
        let p = parse_pokes("# warp\n100 0x8011AC80 bb\n200-210 80001000 1 1\n").unwrap();
        assert_eq!(
            p[0],
            Poke {
                from: 100,
                to: 100,
                addr: 0x8011_AC80,
                value: 0xBB,
                bytes: 4
            }
        );
        assert_eq!(
            p[1],
            Poke {
                from: 200,
                to: 210,
                addr: 0x8000_1000,
                value: 1,
                bytes: 1
            }
        );
        assert!(parse_pokes("100 8011AC80").is_err());
        assert!(parse_pokes("100 8011AC80 1 3").is_err());
        let reversed = parse_pokes("200-100 8011AC80 1").unwrap_err();
        assert!(reversed.contains("before first frame"), "{reversed}");
    }

    #[test]
    fn formats_a_guest_debug_print() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let put = |c: &mut Ctx, at: u32, s: &str| {
            for (i, b) in s.bytes().chain([0]).enumerate() {
                c.mem.write_u8(0x8000_0000 + at + i as u32, b);
            }
        };
        put(&mut c, 0x100, "%s at %08X: %d%% %-3c|%5.2f");
        put(&mut c, 0x200, "load");
        c.r[29] = 0x8000_0800;
        c.r[5] = 0x8000_0200; // %s
        c.r[6] = 0xAB; // %08X
        c.r[7] = (-5i32) as u32 as u64; // %d
        c.mem.write_u32(0x8000_0810, u32::from(b'z')); // %c, slot 4
        let bits = 2.5f64.to_bits(); // %f, slots 6 and 7
        c.mem.write_u32(0x8000_0818, (bits >> 32) as u32);
        c.mem.write_u32(0x8000_081C, bits as u32);
        assert_eq!(
            format_guest(&c, 0x8000_0100, 1),
            "load at 000000AB: -5% z  | 2.50"
        );
        put(&mut c, 0x100, "%05d|%.2s");
        c.r[5] = (-42i32) as u32 as u64;
        c.r[6] = 0x8000_0200;
        assert_eq!(format_guest(&c, 0x8000_0100, 1), "-0042|lo");
    }

    #[test]
    fn a_huge_width_or_precision_is_cut_short() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        for (i, b) in "%9999999999d|%.9999999999f".bytes().chain([0]).enumerate() {
            c.mem.write_u8(0x8000_0100 + i as u32, b);
        }
        c.r[29] = 0x8000_0800;
        let text = format_guest(&c, 0x8000_0100, 1);
        assert!(text.len() <= 3 * 1024, "{} bytes", text.len());
        assert!(text.contains('|'), "both fields printed");
    }

    #[test]
    fn floats_print_as_c_does() {
        assert_eq!(c_float(1.5, 'e', 6), "1.500000e+00");
        assert_eq!(c_float(0.00012, 'E', 2), "1.20E-04");
        assert_eq!(c_float(2.5, 'g', 6), "2.5");
        assert_eq!(c_float(1234567.0, 'g', 6), "1.23457e+06");
        assert_eq!(c_float(0.0001, 'g', 6), "0.0001");
        assert_eq!(c_float(100.0, 'G', 6), "100");
        assert_eq!(c_float(-3.25, 'f', 1), "-3.2");
    }

    /// A state with nothing running and no retrace due.
    fn idle_state() -> State {
        State::new(
            Arc::from(Vec::new()),
            Box::new(crate::devices::Headless),
            Save::in_memory(),
            Settings::default(),
            u64::MAX,
        )
    }

    /// Adds a thread at priority `pri` in state `state` to `st`.
    fn add_thread(st: &mut State, id: u32, pri: i32, state: TState) {
        st.threads.insert(
            id,
            Thread {
                id,
                pri,
                state,
                entry: 0,
                arg: 0,
                sp: 0,
                spawned: false,
                regs: None,
                seq: 0,
                generation: id.into(),
                cv: Arc::default(),
            },
        );
    }

    #[test]
    fn equal_priorities_take_turns_in_the_order_they_became_ready() {
        const FIRST: u32 = 0x8000_0100;
        const SECOND: u32 = 0x8000_0200;
        let mut st = idle_state();
        add_thread(&mut st, FIRST, 10, TState::Stopped);
        add_thread(&mut st, SECOND, 10, TState::Stopped);
        // The higher address became ready first: map order does not decide.
        st.make_ready(SECOND);
        st.make_ready(FIRST);
        assert_eq!(st.best_ready(), Some(SECOND));
        // Ready again (a yield) puts it behind the other.
        st.make_ready(SECOND);
        assert_eq!(st.best_ready(), Some(FIRST));
    }

    #[test]
    fn the_idle_thread_is_never_chosen() {
        let mut st = idle_state();
        add_thread(&mut st, 0x8000_0100, 0, TState::Ready);
        assert_eq!(st.best_ready(), None);
        add_thread(&mut st, 0x8000_0200, 1, TState::Waiting(Wait::Recv(0)));
        assert_eq!(st.best_ready(), None, "a waiting thread is not ready");
    }

    #[test]
    fn a_thread_made_again_in_the_same_memory_is_no_longer_mine() {
        const ID: u32 = 0x8000_0100;
        let mut st = idle_state();
        add_thread(&mut st, ID, 10, TState::Ready);
        GENERATION.with(|g| g.set(u64::from(ID)));
        assert!(still_mine(&st, ID));
        st.threads.get_mut(&ID).unwrap().generation += 1;
        assert!(!still_mine(&st, ID), "a newer osCreateThread");
        assert!(!still_mine(&st, 0x8000_0200), "no such thread");
    }

    /// Writes an OSMesgQueue's valid, first, count and buffer words.
    fn set_queue(c: &mut Ctx, mq: u32, valid: u32, first: u32, count: u32, buf: u32) {
        for (k, v) in [valid, first, count, buf].into_iter().enumerate() {
            c.mem.write_u32(mq + mq::VALID + 4 * k as u32, v);
        }
    }

    #[test]
    fn a_queue_that_is_not_set_up_gives_no_message() {
        const MQ: u32 = 0x8000_0100;
        const BUF: u32 = 0x8000_0200;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        set_queue(&mut c, MQ, 1, 0, 0, BUF);
        assert_eq!(take_message(&mut c, &mut st, MQ), None, "no slots");
        set_queue(&mut c, MQ, 1, 5, 2, BUF);
        assert_eq!(take_message(&mut c, &mut st, MQ), None, "first past count");
        // A set-up queue still gives its message and moves on.
        set_queue(&mut c, MQ, 1, 1, 2, BUF);
        c.mem.write_u32(BUF + 4, 0x1234);
        assert_eq!(take_message(&mut c, &mut st, MQ), Some(0x1234));
        assert_eq!(c.mem.read_u32(MQ + 12), 0, "first wraps");
        assert_eq!(c.mem.read_u32(MQ + 8), 0, "none left");
    }

    #[test]
    fn a_queue_that_is_not_set_up_takes_no_message_and_warns_once() {
        const MQ: u32 = 0x8000_0100;
        const BUF: u32 = 0x8000_0200;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        set_queue(&mut c, MQ, 0, 5, 2, BUF);
        for jam in [false, true, false] {
            assert!(!put_message(&mut c, &mut st, MQ, 7, jam), "jam {jam}");
        }
        assert_eq!(c.mem.read_u32(MQ + 8), 0, "nothing put");
        assert_eq!(c.mem.read_u32(MQ + 12), 5, "first left alone");
        assert_eq!(st.bad_queues.len(), 1, "one warning");
        // A set-up queue still takes messages at both ends.
        set_queue(&mut c, MQ, 0, 0, 2, BUF);
        assert!(put_message(&mut c, &mut st, MQ, 1, false));
        assert!(put_message(&mut c, &mut st, MQ, 2, true));
        assert!(!put_message(&mut c, &mut st, MQ, 3, false), "full");
        assert_eq!(c.mem.read_u32(MQ + 12), 1, "jam moved first back");
        assert_eq!([c.mem.read_u32(BUF), c.mem.read_u32(BUF + 4)], [1, 2]);
    }

    #[test]
    fn a_queue_buffer_outside_ram_is_skipped() {
        const MQ: u32 = 0x8000_0100;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        set_queue(&mut c, MQ, 1, 0, 2, 0x8010_0000);
        assert_eq!(take_message(&mut c, &mut st, MQ), None, "past RAM");
        assert!(!put_message(&mut c, &mut st, MQ, 7, false), "past RAM");
        set_queue(&mut c, MQ, 1, 0, 2, 0x8000_0202);
        assert_eq!(take_message(&mut c, &mut st, MQ), None, "misaligned");
        assert_eq!(c.mem.read_u32(MQ + 8), 1, "queue left alone");
        assert_eq!(st.bad_queues.len(), 1, "one warning per queue");
        // Slot 1 of a buffer at the top of the address space wraps to 0.
        c.mem.write_u32(0, 0x55);
        set_queue(&mut c, MQ, 1, 1, 2, 0xFFFF_FFFC);
        assert_eq!(take_message(&mut c, &mut st, MQ), Some(0x55));
        // A count past i32::MAX is negative to libultra: always full.
        const MQ2: u32 = 0x8000_0180;
        set_queue(&mut c, MQ2, 0x7FFF_FFFF, 0x8000_0001, u32::MAX, 0x8000_0200);
        assert!(!put_message(&mut c, &mut st, MQ2, 7, false));
        assert_eq!(take_message(&mut c, &mut st, MQ2), None);
        assert_eq!(c.mem.read_u32(0x8000_0204), 0, "nothing written");
    }

    #[test]
    fn a_timer_past_the_end_of_the_count_never_comes_due() {
        assert_eq!(due_at(10, 5), 15);
        assert_eq!(due_at(u64::MAX - 1, 5), u64::MAX);
        // A periodic timer due now, whose next time is past the count.
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        c.clock = u64::MAX - 5;
        let t = Timer {
            at: c.clock,
            interval: 100,
            mq: 0x8000_0100,
            msg: 1,
        };
        st.timers.insert(0x8000_0400, t);
        deliver_due(&mut c, &mut st);
        assert_eq!(st.timers[&0x8000_0400].at, u64::MAX);
    }

    #[test]
    fn an_eeprom_command_with_nothing_sent_gets_no_reply() {
        let pads = [Pad::default(); 4];
        let mut save = Save::in_memory();
        save.set_eeprom(0x200).unwrap();
        // Four empty channels, padding, then channel 4 at byte 61 with
        // nothing sent and nothing back: its command byte would be 63.
        let mut pif = [0xFFu8; 64];
        pif[..4].fill(0);
        pif[61..64].copy_from_slice(&[0x40, 0, 0x04]);
        run_pif(&mut pif, &pads, &mut save, false);
        assert_eq!(pif[62] & 0x80, 0x80, "no reply");
    }

    #[test]
    fn pak_check_byte() {
        assert_eq!(pak_crc(&[0; 32]), 0);
        // One set bit gives the polynomial shifted through the rest.
        let mut one = [0u8; 32];
        one[31] = 1;
        assert_eq!(pak_crc(&one), 0x85);
    }

    #[test]
    fn pif_answers_status_buttons_and_an_empty_pak() {
        let pad = Pad {
            connected: true,
            buttons: 0x1000,
            stick_x: 5,
            stick_y: -3,
        };
        let pads = [pad, Pad::default(), Pad::default(), Pad::default()];
        // Port 1: status (1 out, 3 back). Port 2: read buttons, unplugged.
        let mut pif = [0u8; 64];
        let block = [
            1, 3, 0x00, 0xFF, 0xFF, 0xFF, 1, 4, 0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFE,
        ];
        pif[..block.len()].copy_from_slice(&block);
        run_pif(&mut pif, &pads, &mut Save::in_memory(), false);
        assert_eq!(pif[3..6], [0x05, 0x00, 0x00]);
        assert_eq!(pif[7] & 0x80, 0x80);
        // Port 1: buttons.
        let mut pif = [0u8; 64];
        pif[..8].copy_from_slice(&[1, 4, 0x01, 0, 0, 0, 0, 0xFE]);
        run_pif(&mut pif, &pads, &mut Save::in_memory(), false);
        assert_eq!(pif[3..7], [0x10, 0x00, 5, 0xFD]);
        // Port 1: pak read (3 out, 33 back) answers with a bad CRC.
        let mut pif = [0u8; 64];
        pif[..5].copy_from_slice(&[3, 33, 0x02, 0x00, 0x00]);
        pif[38] = 0xFE;
        run_pif(&mut pif, &pads, &mut Save::in_memory(), false);
        assert_eq!(pif[37], 0xFF);
    }

    const QUEUE: u32 = 0x8000_0100;
    const QUEUE_BUF: u32 = 0x8000_0200;

    /// The queue's valid and first words.
    fn valid_and_first(c: &Ctx, mq: u32) -> (u32, u32) {
        (c.mem.read_u32(mq + 8), c.mem.read_u32(mq + 12))
    }

    /// Takes every message left on the queue, in order.
    fn drain(c: &mut Ctx, st: &mut State, mq: u32) -> Vec<u32> {
        std::iter::from_fn(|| take_message(c, st, mq)).collect()
    }

    #[test]
    fn a_queue_ring_wraps_from_its_last_slot_to_its_first() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        // Empty, with the next message going into the last of three slots.
        set_queue(&mut c, QUEUE, 0, 2, 3, QUEUE_BUF);
        for m in [1, 2, 3] {
            assert!(put_message(&mut c, &mut st, QUEUE, m, false), "message {m}");
        }
        let slots = [0, 4, 8].map(|o| c.mem.read_u32(QUEUE_BUF + o));
        assert_eq!(slots, [2, 3, 1], "slot 2, then slots 0 and 1");
        assert_eq!(
            drain(&mut c, &mut st, QUEUE),
            [1, 2, 3],
            "first in, first out"
        );
        assert_eq!(valid_and_first(&c, QUEUE), (0, 2), "first went round once");
    }

    #[test]
    fn a_jammed_message_comes_out_before_the_ones_sent_earlier() {
        // libultra osJamMesg: first = (first + count - 1) % count.
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        set_queue(&mut c, QUEUE, 0, 0, 4, QUEUE_BUF);
        assert!(put_message(&mut c, &mut st, QUEUE, 1, false));
        assert!(put_message(&mut c, &mut st, QUEUE, 2, false));
        assert!(put_message(&mut c, &mut st, QUEUE, 9, true));
        assert_eq!(
            valid_and_first(&c, QUEUE),
            (3, 3),
            "first wrapped back to the last slot"
        );
        assert_eq!(c.mem.read_u32(QUEUE_BUF + 12), 9);
        assert!(put_message(&mut c, &mut st, QUEUE, 8, true));
        assert_eq!(
            drain(&mut c, &mut st, QUEUE),
            [8, 9, 1, 2],
            "latest jam first"
        );
    }

    #[test]
    fn a_full_queue_takes_no_message_until_a_receive_frees_a_slot() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        set_queue(&mut c, QUEUE, 0, 0, 2, QUEUE_BUF);
        assert!(put_message(&mut c, &mut st, QUEUE, 1, false));
        assert!(put_message(&mut c, &mut st, QUEUE, 2, false));
        for jam in [false, true] {
            assert!(
                !put_message(&mut c, &mut st, QUEUE, 7, jam),
                "full, jam {jam}"
            );
        }
        assert_eq!(valid_and_first(&c, QUEUE), (2, 0), "queue left alone");
        assert_eq!(take_message(&mut c, &mut st, QUEUE), Some(1));
        assert!(
            put_message(&mut c, &mut st, QUEUE, 3, false),
            "a slot is free"
        );
        assert_eq!(c.mem.read_u32(QUEUE_BUF), 3, "into the slot just freed");
        assert_eq!(drain(&mut c, &mut st, QUEUE), [2, 3]);
        assert!(st.bad_queues.is_empty(), "a full queue is not a bad one");
    }

    /// A guest thread blocked on `wait`, for seeing whom a queue wakes.
    fn blocked_thread(id: u32, pri: i32, wait: Wait) -> Thread {
        Thread {
            id,
            pri,
            state: TState::Waiting(wait),
            entry: 0,
            arg: 0,
            sp: 0,
            spawned: false,
            regs: None,
            seq: 0,
            generation: 0,
            cv: Arc::new(Condvar::new()),
        }
    }

    fn add_threads(st: &mut State, threads: impl IntoIterator<Item = Thread>) {
        st.threads.extend(threads.into_iter().map(|t| (t.id, t)));
    }

    const OTHER_QUEUE: u32 = 0x8000_0180;

    #[test]
    fn a_receive_wakes_only_the_highest_priority_sender_blocked_on_that_queue() {
        // libultra osRecvMesg pops the queue's fullqueue, kept in priority order.
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        add_threads(
            &mut st,
            [
                blocked_thread(10, 5, Wait::Send(QUEUE)),
                blocked_thread(20, 9, Wait::Send(QUEUE)),
                blocked_thread(30, 50, Wait::Send(OTHER_QUEUE)),
                blocked_thread(40, 60, Wait::Recv(QUEUE)),
            ],
        );
        set_queue(&mut c, QUEUE, 1, 0, 1, QUEUE_BUF);
        assert_eq!(take_message(&mut c, &mut st, QUEUE), Some(0));
        assert_eq!(st.threads[&20].state, TState::Ready);
        assert_eq!(st.threads[&10].state, TState::Waiting(Wait::Send(QUEUE)));
        assert_eq!(
            st.threads[&30].state,
            TState::Waiting(Wait::Send(OTHER_QUEUE))
        );
        assert_eq!(st.threads[&40].state, TState::Waiting(Wait::Recv(QUEUE)));
    }

    #[test]
    fn a_send_wakes_only_the_highest_priority_receiver_blocked_on_that_queue() {
        // libultra osSendMesg pops the queue's mtqueue, kept in priority order.
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        add_threads(
            &mut st,
            [
                blocked_thread(10, 9, Wait::Recv(QUEUE)),
                blocked_thread(20, 5, Wait::Recv(QUEUE)),
                blocked_thread(30, 50, Wait::Recv(OTHER_QUEUE)),
            ],
        );
        set_queue(&mut c, QUEUE, 0, 0, 2, QUEUE_BUF);
        assert!(put_message(&mut c, &mut st, QUEUE, 1, false));
        assert_eq!(st.threads[&10].state, TState::Ready);
        assert_eq!(st.threads[&20].state, TState::Waiting(Wait::Recv(QUEUE)));
        assert_eq!(
            st.threads[&30].state,
            TState::Waiting(Wait::Recv(OTHER_QUEUE))
        );
    }

    const TIMER: u32 = 0x8000_0400;
    const TIMER_MSG: u32 = 0x77;

    /// A state with one timer on [`QUEUE`], due at `at`.
    fn state_with_timer(c: &mut Ctx, at: u64, interval: u64) -> State {
        let mut st = idle_state();
        set_queue(c, QUEUE, 0, 0, 8, QUEUE_BUF);
        let t = Timer {
            at,
            interval,
            mq: QUEUE,
            msg: TIMER_MSG,
        };
        st.timers.insert(TIMER, t);
        st
    }

    #[test]
    fn a_periodic_timer_posts_and_re_arms_one_interval_later() {
        // libultra __osTimerInterrupt: t->value = t->interval, then re-inserted.
        const AT: u64 = 1000;
        const INTERVAL: u64 = 500;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = state_with_timer(&mut c, AT, INTERVAL);
        c.clock = AT - 1;
        deliver_due(&mut c, &mut st);
        assert_eq!(valid_and_first(&c, QUEUE).0, 0, "not due yet");
        for n in 1..=3 {
            c.clock = st.timers[&TIMER].at;
            deliver_due(&mut c, &mut st);
            assert_eq!(valid_and_first(&c, QUEUE).0, n, "post {n}");
            assert_eq!(st.timers[&TIMER].at, AT + n as u64 * INTERVAL);
        }
        assert_eq!(drain(&mut c, &mut st, QUEUE), [TIMER_MSG; 3]);
    }

    #[test]
    fn a_late_periodic_timer_re_arms_one_interval_after_it_is_serviced() {
        // libultra __osTimerInterrupt sets value = interval relative to the
        // count it read, so a late timer fires once, not once per lost period.
        const AT: u64 = 1000;
        const INTERVAL: u64 = 500;
        const LATE_BY: u64 = 3 * INTERVAL + 1;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = state_with_timer(&mut c, AT, INTERVAL);
        c.clock = AT + LATE_BY;
        deliver_due(&mut c, &mut st);
        assert_eq!(st.timers[&TIMER].at, c.clock + INTERVAL);
        deliver_due(&mut c, &mut st);
        assert_eq!(valid_and_first(&c, QUEUE).0, 1, "one post, no backlog");
    }

    #[test]
    fn a_one_shot_timer_posts_once_and_is_gone() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = state_with_timer(&mut c, 1000, 0);
        c.clock = 5000;
        deliver_due(&mut c, &mut st);
        deliver_due(&mut c, &mut st);
        assert!(st.timers.is_empty());
        assert_eq!(drain(&mut c, &mut st, QUEUE), [TIMER_MSG]);
    }

    /// PI bus address of the SRAM and flash save chips.
    const SAVE_BUS: u32 = crate::save::SRAM_BASE;
    /// PI bus address of cartridge ROM.
    const CART_BUS: u32 = 0x1000_0000;
    const PI_READ: u32 = 0;
    const PI_WRITE: u32 = 1;
    const DMA_RAM: u32 = 0x8000_0400;
    const FLASH_PAGE: usize = 128;

    /// A context whose save chip is flash, set to `mode`; `None` for SRAM.
    fn ctx_with_save_chip(mode: Option<u8>) -> Ctx {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut flash = Flash::default();
        if let Some(m) = mode {
            flash.used = true;
            flash.mode = m;
        }
        c.mem.set_io(n64rusty_runtime::Io {
            sp_mem: vec![0; 0x2000],
            rom: Arc::from(Vec::new()),
            regs: Default::default(),
            flash,
        });
        c
    }

    fn ram_bytes(c: &Ctx, at: u32, n: usize) -> Vec<u8> {
        (0..n as u32).map(|k| c.mem.read_u8(at + k)).collect()
    }

    fn put_ram(c: &mut Ctx, at: u32, bytes: &[u8]) {
        for (k, &b) in bytes.iter().enumerate() {
            c.mem.write_u8(at + k as u32, b);
        }
    }

    fn saved(st: &State, off: usize, n: usize) -> Vec<u8> {
        let mut out = vec![0; n];
        st.save.read(off, &mut out);
        out
    }

    fn flash_ops_queue(c: &mut Ctx) -> &mut Vec<FlashOp> {
        &mut c.mem.io_mut().unwrap().flash.ops
    }

    #[test]
    fn flash_read_mode_reads_the_array_at_twice_the_bus_offset() {
        // libultra osFlashReadArray halves the array offset for the bus.
        const BUS_OFFSET: u32 = 0x100;
        let mut c = ctx_with_save_chip(Some(flash_mode::READ));
        let mut st = idle_state();
        st.save
            .write(2 * BUS_OFFSET as usize, &[1, 2, 3, 4, 5, 6, 7, 8]);
        pi_dma(&mut c, &mut st, PI_READ, SAVE_BUS + BUS_OFFSET, DMA_RAM, 8);
        assert_eq!(ram_bytes(&c, DMA_RAM, 8), [1, 2, 3, 4, 5, 6, 7, 8]);
    }

    #[test]
    fn flash_id_mode_reads_the_chip_id() {
        // libultra osFlashReadId DMAs exactly 8 bytes of ID.
        let mut c = ctx_with_save_chip(Some(flash_mode::ID));
        let mut st = idle_state();
        pi_dma(&mut c, &mut st, PI_READ, SAVE_BUS, DMA_RAM, 8);
        assert_eq!(ram_bytes(&c, DMA_RAM, 8), Flash::ID);
    }

    #[test]
    fn a_flash_page_write_fills_the_buffer_and_a_program_stores_it() {
        // libultra osFlashWriteBuffer DMAs 128 bytes; osFlashWriteArray programs them.
        const PAGE_AT: usize = 3 * FLASH_PAGE;
        let page: Vec<u8> = (0..FLASH_PAGE as u8).map(|i| i | 0x80).collect();
        let mut c = ctx_with_save_chip(Some(flash_mode::PAGE_BUFFER));
        let mut st = idle_state();
        put_ram(&mut c, DMA_RAM, &page);
        pi_dma(
            &mut c,
            &mut st,
            PI_WRITE,
            SAVE_BUS,
            DMA_RAM,
            FLASH_PAGE as u32,
        );
        assert_eq!(st.flash_page.as_slice(), page.as_slice());
        assert_eq!(
            saved(&st, PAGE_AT, FLASH_PAGE),
            [0; FLASH_PAGE],
            "not stored yet"
        );
        flash_ops_queue(&mut c).push(FlashOp::Program { offset: PAGE_AT });
        flash_ops(&mut c, &mut st);
        assert_eq!(saved(&st, PAGE_AT, FLASH_PAGE), page);
        assert!(flash_ops_queue(&mut c).is_empty(), "each op applied once");
    }

    #[test]
    fn a_flash_erase_sets_its_bytes_to_ff_before_a_later_read() {
        const SECTOR: usize = 0x4000;
        let mut c = ctx_with_save_chip(Some(flash_mode::READ));
        let mut st = idle_state();
        st.save.write(0, &[0x12; 16]);
        st.save.write(SECTOR, &[0x34; 16]);
        flash_ops_queue(&mut c).push(FlashOp::Erase {
            offset: 0,
            len: SECTOR,
        });
        // The DMA applies the pending erase first.
        pi_dma(&mut c, &mut st, PI_READ, SAVE_BUS, DMA_RAM, 8);
        assert_eq!(ram_bytes(&c, DMA_RAM, 8), [0xFF; 8]);
        assert_eq!(saved(&st, SECTOR, 16), [0x34; 16], "next sector kept");
    }

    #[test]
    fn a_dma_write_to_flash_outside_page_buffer_mode_changes_nothing() {
        let mut c = ctx_with_save_chip(Some(flash_mode::READ));
        let mut st = idle_state();
        put_ram(&mut c, DMA_RAM, &[0x55; 8]);
        pi_dma(&mut c, &mut st, PI_WRITE, SAVE_BUS, DMA_RAM, 8);
        assert_eq!(saved(&st, 0, 8), [0; 8]);
        assert_eq!(st.flash_page, [0xFF; FLASH_PAGE], "page buffer untouched");
    }

    #[test]
    fn sram_dma_writes_and_reads_back_at_the_bus_offset() {
        const BUS_OFFSET: u32 = 0x10;
        let mut c = ctx_with_save_chip(None);
        let mut st = idle_state();
        put_ram(&mut c, DMA_RAM, &[9, 8, 7, 6]);
        pi_dma(&mut c, &mut st, PI_WRITE, SAVE_BUS + BUS_OFFSET, DMA_RAM, 4);
        assert_eq!(saved(&st, BUS_OFFSET as usize, 4), [9, 8, 7, 6]);
        put_ram(&mut c, DMA_RAM, &[0; 4]);
        pi_dma(&mut c, &mut st, PI_READ, SAVE_BUS + BUS_OFFSET, DMA_RAM, 4);
        assert_eq!(ram_bytes(&c, DMA_RAM, 4), [9, 8, 7, 6]);
    }

    #[test]
    fn cart_copy_fills_with_zeros_past_the_end_of_the_rom() {
        const ROM_LEN: usize = 0x10;
        const FROM: u32 = 8;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        st.rom = Arc::from(vec![0xAA; ROM_LEN]);
        put_ram(&mut c, DMA_RAM, &[0x55; 0x10]);
        pi_dma(&mut c, &mut st, PI_READ, CART_BUS + FROM, DMA_RAM, 0x10);
        assert_eq!(ram_bytes(&c, DMA_RAM, 8), [0xAA; 8], "the rest of the ROM");
        assert_eq!(ram_bytes(&c, DMA_RAM + 8, 8), [0; 8], "past its end");
        assert_eq!(
            st.dma_copies(),
            [(FROM, DMA_RAM, 0x10)],
            "logged as a ROM offset"
        );
    }

    #[test]
    fn a_dma_running_past_ram_moves_only_what_fits() {
        const RAM: usize = 0x1000;
        const FROM_END: u32 = 8;
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(RAM));
        let mut st = idle_state();
        st.rom = Arc::from(vec![0xAA; 0x100]);
        let near_end = 0x8000_0000 + RAM as u32 - FROM_END;
        pi_dma(&mut c, &mut st, PI_READ, CART_BUS, near_end, 0x100);
        assert_eq!(ram_bytes(&c, near_end, 8), [0xAA; 8]);
        assert!(st.warned_dma_past_ram);
        // Starting past the end, or a huge length, moves nothing.
        pi_dma(&mut c, &mut st, PI_READ, CART_BUS, 0x8000_2000, 0x10);
        pi_dma(&mut c, &mut st, PI_READ, CART_BUS, near_end, u32::MAX);
        // Save memory too.
        let mut c = ctx_with_save_chip(None);
        pi_dma(&mut c, &mut st, PI_WRITE, SAVE_BUS, near_end, 0x100);
        pi_dma(&mut c, &mut st, PI_READ, SAVE_BUS, 0x8000_2000, 0x100);
    }

    #[test]
    fn a_dma_write_to_cartridge_rom_is_dropped() {
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        let mut st = idle_state();
        st.rom = Arc::from(vec![0xAA; 0x10]);
        put_ram(&mut c, DMA_RAM, &[0x55; 0x10]);
        pi_dma(&mut c, &mut st, PI_WRITE, CART_BUS, DMA_RAM, 0x10);
        assert_eq!(*st.rom, [0xAA; 0x10]);
        assert!(st.dma_log.is_empty(), "not a copy into RAM");
        assert_eq!(ram_bytes(&c, DMA_RAM, 0x10), [0x55; 0x10]);
    }
}
