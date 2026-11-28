//! Runs calls into code that has no translation (code a game loads to an
//! address no run saw it at, for example) with the reference interpreter, so
//! the game goes on instead of stopping. Calls it makes into translated code
//! or replaced system routines go back through [`Ctx::call`]; calls between
//! untranslated functions stay in the interpreter but cost the same time.
//!
//! Each function run this way is saved like a missed call (see
//! `record_run`), so the next translate covers it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use n64rusty_refcpu::{Cpu, Stop};
use n64rusty_runtime::Ctx;

use crate::os::{positions, with_interp};

/// Interpreted functions: entry address to (start, length) of the RAM
/// snapshot saved for it when first run. The bytes themselves go to disk
/// then (see [`install`]), so a run that interprets every call does not keep
/// up to 8 MiB of RAM for each function.
pub(crate) type Seen = BTreeMap<u32, (u32, usize)>;

/// What the interpreter keeps for one run. It lives in that run's state
/// (`os::Settings`) and is reached with [`with_interp`], because
/// `Ctx::on_missing` is a plain `fn(&mut Ctx, u32)`; the next run starts
/// from an empty one.
#[derive(Default)]
pub(crate) struct Interp {
    /// The functions interpreted so far, for this run's log.
    seen: Seen,
    /// How the code it interprets is saved; none before [`install`].
    saver: Option<Saver>,
    /// `N64RUSTY_WATCH=addr` (hex): the interpreter prints each change of
    /// the RAM word there with the instruction it noticed it before. A
    /// debugging aid, read at [`install`].
    watch: Option<usize>,
    /// The watched word as last seen.
    watched: u32,
}

/// Where the interpreter was last, for the crash report. Atomics on the run
/// itself (see `os::positions`), not in its locked state, so the
/// interpreter can note them on every device or TLB instruction without
/// taking the run's lock.
#[derive(Debug, Default)]
pub struct Positions {
    /// Where the interpreter last left its own RAM path (a device register,
    /// a TLB address, a bad pointer): the instruction a crash there is at.
    pub(crate) last_pc: AtomicU32,
    /// The instruction at the interpreter's last TLB miss.
    pub(crate) miss_pc: AtomicU32,
}

impl Positions {
    /// The last position outside plain RAM and the last TLB miss.
    pub(crate) fn get(&self) -> (u32, u32) {
        (
            self.last_pc.load(Ordering::Relaxed),
            self.miss_pc.load(Ordering::Relaxed),
        )
    }
}

impl std::fmt::Debug for Interp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interp")
            .field("seen", &self.seen)
            .field("saving", &self.saver.is_some())
            .field("watch", &self.watch)
            .finish_non_exhaustive()
    }
}

/// The RAM range to save around a function, given RAM and its address.
pub(crate) type Snapshot = Box<dyn Fn(&[u8], u32) -> Option<(u32, u32)> + Send>;

/// How this run saves the code it interprets.
struct Saver {
    /// The RAM range to save for a function.
    region: Snapshot,
    /// The folder the snapshots go to, as `<start>_<entry>.bin`.
    images: PathBuf,
    /// Whether a failed write has been reported (once per run).
    warned: bool,
}

/// MIPS opcodes (the top 6 bits of a word) and fields the interpreter
/// decodes itself.
mod op {
    /// The SPECIAL opcode group, told apart by `funct` (the low 6 bits).
    pub const SPECIAL: u32 = 0x00;
    /// `funct` of JALR in the SPECIAL group.
    pub const FUNCT_JALR: u32 = 0x09;
    pub const JAL: u32 = 0x03;
    /// Coprocessor 0, told apart by `rs`.
    pub const COP0: u32 = 0x10;
    /// `rs` of MFC0 in the COP0 group.
    pub const COP0_MF: u32 = 0x00;
    /// `rs` of MTC0 in the COP0 group.
    pub const COP0_MT: u32 = 0x04;
    /// `rs` of the TLB instructions (TLBR, TLBWI, TLBWR, TLBP, ERET).
    pub const COP0_CO: u32 = 0x10;
    pub const LB: u32 = 0x20;
    pub const LH: u32 = 0x21;
    pub const LW: u32 = 0x23;
    pub const LBU: u32 = 0x24;
    pub const LHU: u32 = 0x25;
    pub const LWU: u32 = 0x27;
    pub const SB: u32 = 0x28;
    pub const SH: u32 = 0x29;
    pub const SW: u32 = 0x2B;
    pub const LD: u32 = 0x37;
    pub const SD: u32 = 0x3F;
}

/// The physical RAM word `N64RUSTY_WATCH` names, if it is set. A value that
/// is not a hex address is reported, so the watch does not quietly do
/// nothing.
fn watch_addr() -> Option<usize> {
    let v = std::env::var("N64RUSTY_WATCH").ok()?;
    match crate::parse_hex(&v) {
        Ok(a) => Some((a & crate::PHYS_MASK & !3) as usize),
        Err(_) => {
            eprintln!("warning: N64RUSTY_WATCH={v}: not a hex address");
            None
        }
    }
}

/// Makes `ctx` interpret calls to untranslated code, keeping what it finds
/// in `interp`, the run's own (see [`Interp`]). `region` gives the RAM
/// range to save for a function it runs; the bytes are written to `images`
/// when the function first runs, as `<start>_<entry>.bin`.
pub(crate) fn install(ctx: &mut Ctx, interp: &mut Interp, region: Snapshot, images: PathBuf) {
    interp.saver = Some(Saver {
        region,
        images,
        warned: false,
    });
    interp.watch = watch_addr();
    ctx.on_missing = Some(run);
}

/// The functions this thread's run interpreted so far, with their saved
/// RAM ranges.
pub(crate) fn seen() -> Seen {
    with_interp(|i| i.seen.clone())
}

/// Writes `bytes`, the RAM from `lo` around the function at `entry`, to
/// `images`.
fn save_image(images: &Path, lo: u32, entry: u32, bytes: &[u8]) -> std::io::Result<PathBuf> {
    let path = images.join(format!("{lo:08x}_{entry:08x}.bin"));
    std::fs::create_dir_all(images)?;
    std::fs::write(&path, bytes)?;
    Ok(path)
}

/// Saves the RAM around `entry` as it is now, and returns the (start,
/// length) to record. A failed write is reported once and recorded as
/// length 0, so the run log never names an image that is not there.
fn snapshot(ctx: &Ctx, saver: Option<&mut Saver>, entry: u32) -> (u32, usize) {
    let Some(saver) = saver else {
        return (entry, 0);
    };
    let (lo, hi) = (saver.region)(ctx.mem.bytes(), entry).unwrap_or((entry, entry));
    let at = |a: u32| (ctx.mem.kseg0(a) & crate::PHYS_MASK) as usize;
    let bytes = ctx.mem.bytes().get(at(lo)..at(hi)).unwrap_or_default();
    if bytes.is_empty() {
        return (lo, 0);
    }
    match save_image(&saver.images, lo, entry, bytes) {
        Ok(_) => (lo, bytes.len()),
        Err(e) => {
            if !saver.warned {
                saver.warned = true;
                eprintln!(
                    "warning: could not save interpreted code to {}: {e} (later failures not shown)",
                    saver.images.display()
                );
            }
            (lo, 0)
        }
    }
}

fn load(cpu: &mut Cpu, c: &Ctx) {
    (cpu.r, cpu.hi, cpu.lo, cpu.f, cpu.fcr31, cpu.fr) = (c.r, c.hi, c.lo, c.f, c.fcr31, c.fr);
    // The callee may have written the TLB.
    if cpu.map_version != c.mem.map_version() {
        cpu.set_map(c.mem.map().to_vec());
        cpu.map_version = c.mem.map_version();
    }
}

fn store(cpu: &Cpu, c: &mut Ctx) {
    (c.r, c.hi, c.lo, c.f, c.fcr31, c.fr) = (cpu.r, cpu.hi, cpu.lo, cpu.f, cpu.fcr31, cpu.fr);
}

/// Prints a change of the watched RAM word at `at` (see [`Interp::watch`]),
/// noticed before the instruction at `pc`, whose return address is `ra`.
fn report_watch(ctx: &Ctx, at: usize, pc: u32, ra: u32) {
    let now = ctx
        .mem
        .bytes()
        .get(at..at + 4)
        .map(|b| u32::from_be_bytes(b.try_into().unwrap()));
    // A lock per instruction, only while debugging with a watch.
    let last = with_interp(|i| std::mem::replace(&mut i.watched, now.unwrap_or(0)));
    if let Some(now) = now.filter(|&n| n != last) {
        eprintln!("watch: {last:#010x} -> {now:#010x} before {pc:#010x} (ra {ra:#010x})");
    }
}

/// Where `word` at `pc` calls: the target of a JAL, or of a JALR that links
/// (with rd = 0 it is a plain jump). None for anything else.
fn call_target(word: u32, pc: u32, cpu: &Cpu) -> Option<u32> {
    match word >> 26 {
        op::JAL => Some((pc & 0xF000_0000) | (word & 0x03FF_FFFF) << 2),
        op::SPECIAL if word & 0x3F == op::FUNCT_JALR && (word >> 11) & 31 != 0 => {
            Some(cpu.r[(word >> 21) as usize & 31] as u32)
        }
        _ => None,
    }
}

fn run(ctx: &mut Ctx, entry: u32) {
    // Code `--interpret` sends here may have a translation: nothing to save.
    let translated = ctx.interpret.is_some() && ctx.has_translation(entry);
    let (first, watch) = with_interp(|i| (!translated && !i.seen.contains_key(&entry), i.watch));
    if first {
        // The image is written with the run's lock released: the saver is
        // taken out for it and put back.
        let mut saver = with_interp(|i| i.saver.take());
        let saved = snapshot(ctx, saver.as_mut(), entry);
        with_interp(|i| {
            i.saver = saver;
            i.seen.insert(entry, saved);
        });
    }
    let mut cpu = Cpu::new(Vec::new());
    load(&mut cpu, ctx);
    // The function is done when it returns to its caller.
    let stop = ctx.r[31] as u32;
    cpu.jump_to(entry);
    // The 4 KiB page of code known to be mapped. Forgotten after anything
    // that can run game code or bring pages in (and so push others out).
    let mut known = u32::MAX;
    // Where the next instruction in sequence would be: translated code is
    // looked for only where execution jumped to.
    // shortcut: code that runs on into the start of a translated function
    // without a jump stays here; no game has needed it.
    let mut next = entry;
    while cpu.pc != stop {
        let pc = cpu.pc;
        if pc >> 12 != known {
            if ctx.unmapped(pc) {
                // Code in a page not loaded yet: the game's refill routine
                // loads it, as on a TLB miss.
                store(&cpu, ctx);
                positions().miss_pc.store(pc, Ordering::Relaxed);
                ctx.tlb_miss(pc);
                load(&mut cpu, ctx);
            }
            known = pc >> 12;
        }
        let jumped = pc != next;
        next = pc.wrapping_add(4);
        if jumped && pc != entry && ctx.has_translation(pc) {
            // A call (or tail jump) into translated code: run it there, then
            // carry on at the return address it leaves.
            store(&cpu, ctx);
            ctx.call(pc);
            known = u32::MAX;
            load(&mut cpu, ctx);
            cpu.jump_to(ctx.r[31] as u32);
            continue;
        }
        // Fetched once, here, and handed to the CPU. A fetch it cannot make
        // fails again in `step` below, as before.
        let fetched = cpu.fetch(ctx.mem.bytes());
        let word = match fetched {
            Ok(w) => w,
            Err(_) => ctx.mem.read_u32(pc),
        };
        if let Some(at) = watch {
            report_watch(ctx, at, pc, cpu.r[31] as u32);
        }
        let target = call_target(word, pc, &cpu);
        // Calls into translated code are charged by `Ctx::call`, except a
        // call back to `entry` (recursion under `--interpret`), which stays
        // here.
        let calls = target.is_some_and(|t| t == entry || !ctx.has_translation(t));
        let stepped = match fetched {
            Ok(w) => cpu.step_word(ctx.mem.bytes_mut(), w),
            Err(e) => Err(e),
        };
        if let Err(e) = stepped {
            if let Stop::BadAccess { addr, .. } = e {
                if ctx.unmapped(addr) {
                    store(&cpu, ctx);
                    positions().miss_pc.store(cpu.pc, Ordering::Relaxed);
                    let mapped = ctx.tlb_miss(addr);
                    known = u32::MAX;
                    load(&mut cpu, ctx);
                    if mapped {
                        // The instruction did nothing yet: run it again.
                        continue;
                    }
                }
            }
            // The reference CPU knows plain RAM only: COP0 and device
            // registers go through the runtime, as translated code does.
            if !outside(&mut cpu, ctx, word) {
                panic!("interpreting untranslated code from {entry:#010x}: {e:?}");
            }
            cpu.skip();
            // It may have been a TLB write.
            known = u32::MAX;
        }
        if calls {
            // A call inside untranslated code costs what a translated call
            // does; the deadline handler may switch threads, so the
            // registers go through `ctx`.
            store(&cpu, ctx);
            ctx.tick(pc);
            known = u32::MAX;
            load(&mut cpu, ctx);
        }
    }
    store(&cpu, ctx);
}

/// Runs `word` at `cpu.pc` through `ctx` if it is a COP0 move, a TLB
/// instruction or a load or store the reference CPU cannot reach; returns
/// whether it did.
fn outside(cpu: &mut Cpu, ctx: &mut Ctx, word: u32) -> bool {
    // A crash from here reports this instruction and its registers.
    positions().last_pc.store(cpu.pc, Ordering::Relaxed);
    store(cpu, ctx);
    let (rs, rt, rd) = (
        (word >> 21) & 31,
        (word >> 16) as usize & 31,
        (word >> 11) as usize & 31,
    );
    let ea = (cpu.r[rs as usize] as u32).wrapping_add(word as u16 as i16 as i32 as u32);
    let t = cpu.r[rt];
    let sx = |v: u32| v as i32 as i64 as u64;
    let v = match word >> 26 {
        op::COP0 if rs == op::COP0_MF => ctx.mfc0(rd),
        op::COP0 if rs == op::COP0_MT => {
            ctx.mtc0(rd, t);
            return true;
        }
        op::COP0 if rs == op::COP0_CO => {
            store(cpu, ctx);
            ctx.tlb(word & 0x3F);
            load(cpu, ctx);
            return true;
        }
        op::LB => ctx.mem.read_u8(ea) as i8 as i64 as u64,
        op::LBU => u64::from(ctx.mem.read_u8(ea)),
        op::LH => ctx.mem.read_u16(ea) as i16 as i64 as u64,
        op::LHU => u64::from(ctx.mem.read_u16(ea)),
        op::LW => sx(ctx.mem.read_u32(ea)),
        op::LWU => u64::from(ctx.mem.read_u32(ea)),
        op::LD => ctx.mem.read_u64(ea),
        op::SB => {
            ctx.mem.write_u8(ea, t as u8);
            return true;
        }
        op::SH => {
            ctx.mem.write_u16(ea, t as u16);
            return true;
        }
        op::SW => {
            ctx.mem.write_u32(ea, t as u32);
            return true;
        }
        op::SD => {
            ctx.mem.write_u64(ea, t);
            return true;
        }
        _ => return false,
    };
    if rt != 0 {
        cpu.r[rt] = v;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use n64rusty_runtime::{sx32, Memory};

    /// Starts a run of its own on this test's thread, with `ctx` its
    /// context, interpreting untranslated code (see [`install`]).
    fn start(ctx: &mut Ctx, region: Snapshot, images: PathBuf) {
        let mut settings = crate::os::Settings::default();
        install(ctx, &mut settings.interp, region, images);
        crate::os::tests::enter_settings(settings, ctx);
    }

    /// A caller: addiu sp,sp,-8; sw ra,0(sp); jal 0x80002000; nop;
    /// lw ra,0(sp); addiu v0,v0,1; jr ra; addiu sp,sp,8
    const CALLS_0X80002000: [u32; 8] = [
        0x27BD_FFF8,
        0xAFBF_0000,
        0x0C00_0800,
        0,
        0x8FBF_0000,
        0x2442_0001,
        0x03E0_0008,
        0x27BD_0008,
    ];

    /// Writes the code words `code` to RAM from `at`.
    fn write_code(ctx: &mut Ctx, at: u32, code: &[u32]) {
        for (k, w) in code.iter().enumerate() {
            ctx.mem.write_u32(at + 4 * k as u32, *w);
        }
    }

    /// An empty folder for one test's saved images.
    fn images_dir(test: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("n64rusty-interp-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn each_function_is_saved_as_it_was_when_first_run() {
        const BLOB: u32 = 0x8000_4000;
        const BLOB_END: u32 = BLOB + 0x20;
        let images = images_dir("first-run");
        let mut ctx = Ctx::new(Memory::new(0x10000));
        // Two functions, each `jr ra; nop`, in one blob of written code.
        for f in [BLOB, BLOB + 0x10] {
            ctx.mem.write_u32(f, 0x03E0_0008);
        }
        start(
            &mut ctx,
            Box::new(|_, _| Some((BLOB, BLOB_END))),
            images.clone(),
        );
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(BLOB);
        // The blob changes after the first function ran, before the second.
        ctx.mem.write_u32(BLOB + 0x08, 0x1234_5678);
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(BLOB + 0x10);
        // Changed again, then the first runs again: its image stays.
        ctx.mem.write_u32(BLOB + 0x0C, 0x9ABC_DEF0);
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(BLOB);
        let seen = seen();
        assert_eq!(seen[&BLOB], (BLOB, 0x20));
        assert_eq!(seen[&(BLOB + 0x10)], (BLOB, 0x20));
        let image = |name: &str| std::fs::read(images.join(name)).unwrap();
        let (first, second) = (
            image("80004000_80004000.bin"),
            image("80004000_80004010.bin"),
        );
        assert_eq!(first[..4], 0x03E0_0008u32.to_be_bytes());
        assert_eq!(first[0x08..0x10], [0; 8], "as it was when first run");
        assert_eq!(second[0x08..0x0C], 0x1234_5678u32.to_be_bytes());
        assert_eq!(second[0x0C..0x10], [0; 4]);
        std::fs::remove_dir_all(images).unwrap();
    }

    #[test]
    fn a_failed_save_records_nothing_to_translate() {
        let mut ctx = Ctx::new(Memory::new(0x10000));
        ctx.mem.write_u32(0x8000_4000, 0x03E0_0008);
        // A file where the folder should be: the write fails.
        let images = images_dir("failed-save");
        std::fs::write(&images, b"not a folder").unwrap();
        start(&mut ctx, Box::new(|_, a| Some((a, a + 32))), images.clone());
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(0x8000_4000);
        assert_eq!(
            seen()[&0x8000_4000],
            (0x8000_4000, 0),
            "no image, no length"
        );
        std::fs::remove_file(images).unwrap();
    }

    #[test]
    fn untranslated_code_runs_and_calls_translated_code() {
        fn translated(c: &mut Ctx) {
            c.r[2] = 41;
        }
        let mut ctx = Ctx::new(Memory::new(0x10000));
        write_code(&mut ctx, 0x8000_1000, &CALLS_0X80002000);
        ctx.register(0x8000_2000, translated);
        start(
            &mut ctx,
            Box::new(|_, a| Some((a, a + 32))),
            images_dir("calls-translated"),
        );
        ctx.r[29] = sx32(0x8000_8000);
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(0x8000_1000);
        assert_eq!(ctx.r[2], 42);
        assert_eq!(ctx.r[29], sx32(0x8000_8000));
        assert_eq!(seen()[&0x8000_1000], (0x8000_1000, 32));
    }

    #[test]
    fn calls_into_saved_image_code_run_its_translation() {
        fn translated(c: &mut Ctx) {
            c.r[2] = 41;
        }
        let mut ctx = Ctx::new(Memory::new(0x10000));
        write_code(&mut ctx, 0x8000_3000, &CALLS_0X80002000);
        // The callee's bytes (jr ra; nop) would leave v0 alone if run raw.
        ctx.mem.write_u32(0x8000_2000, 0x03E0_0008);
        let bytes = [0x03, 0xE0, 0x00, 0x08, 0, 0, 0, 0];
        ctx.register_image_fn(
            0x8000_2000,
            8,
            n64rusty_runtime::code_hash(&bytes),
            translated,
        );
        start(
            &mut ctx,
            Box::new(|_, a| Some((a, a + 32))),
            images_dir("image-translation"),
        );
        ctx.r[29] = sx32(0x8000_8000);
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(0x8000_3000);
        assert_eq!(ctx.r[2], 42);
    }

    #[test]
    fn cop0_moves_go_through_the_runtime() {
        let mut ctx = Ctx::new(Memory::new(0x10000));
        // mtc0 a0,Status; mfc0 v0,Status; jr ra; nop
        write_code(
            &mut ctx,
            0x8000_3000,
            &[0x4084_6000, 0x4002_6000, 0x03E0_0008, 0],
        );
        start(
            &mut ctx,
            Box::new(|_, a| Some((a, a + 32))),
            images_dir("cop0"),
        );
        ctx.r[4] = 0x1234;
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(0x8000_3000);
        assert_eq!(ctx.r[2], 0x1234);
    }

    /// Calls `code`, written at 0x80003000, through the interpreter with
    /// t9 pointing at an untranslated `jr ra; nop` at 0x80003100. Returns
    /// the calls charged.
    fn calls_charged(test: &str, code: &[u32]) -> u64 {
        let mut ctx = Ctx::new(Memory::new(0x10000));
        write_code(&mut ctx, 0x8000_3000, code);
        write_code(&mut ctx, 0x8000_3100, &[0x03E0_0008, 0]);
        start(
            &mut ctx,
            Box::new(|_, a| Some((a, a + 32))),
            images_dir(test),
        );
        ctx.r[25] = sx32(0x8000_3100);
        ctx.r[29] = sx32(0x8000_8000);
        ctx.r[31] = sx32(0x8000_0F00);
        let before = ctx.calls;
        ctx.call(0x8000_3000);
        ctx.calls - before
    }

    #[test]
    fn a_jalr_that_links_is_a_call_and_one_into_zero_is_a_jump() {
        // A function that only returns.
        let none = calls_charged("jalr-none", &[0x03E0_0008, 0]);
        // jalr zero,t9; nop: a tail jump.
        let jump = calls_charged("jalr-jump", &[0x0320_0009, 0]);
        // addiu sp,sp,-8; sw ra,0(sp); jalr ra,t9; nop; lw ra,0(sp);
        // jr ra; addiu sp,sp,8
        let call = calls_charged(
            "jalr-call",
            &[
                0x27BD_FFF8,
                0xAFBF_0000,
                0x0320_F809,
                0,
                0x8FBF_0000,
                0x03E0_0008,
                0x27BD_0008,
            ],
        );
        assert_eq!(jump, none, "a jump is not charged as a call");
        assert_eq!(call, none + 1, "a linking jalr is");
    }

    #[test]
    #[should_panic(expected = "interpreting untranslated code from 0x80003000")]
    fn an_instruction_nothing_can_run_stops_the_run() {
        let mut ctx = Ctx::new(Memory::new(0x10000));
        // Opcode 0x3B is reserved on the console's CPU.
        write_code(&mut ctx, 0x8000_3000, &[0xEC00_0000, 0x03E0_0008, 0]);
        start(
            &mut ctx,
            Box::new(|_, a| Some((a, a + 12))),
            images_dir("reserved"),
        );
        ctx.r[31] = sx32(0x8000_0F00);
        ctx.call(0x8000_3000);
    }

    #[test]
    fn each_run_keeps_its_own_interpreter_state() {
        let images = images_dir("two-runs");
        // The first run interprets a COP0 move at 0x80003000.
        let mut first = Ctx::new(Memory::new(0x10000));
        // mtc0 a0,Status; jr ra; nop
        write_code(&mut first, 0x8000_3000, &[0x4084_6000, 0x03E0_0008, 0]);
        start(
            &mut first,
            Box::new(|_, a| Some((a, a + 12))),
            images.clone(),
        );
        first.r[31] = sx32(0x8000_0F00);
        first.call(0x8000_3000);
        positions().miss_pc.store(0x8000_3004, Ordering::Relaxed);
        assert_eq!(seen().keys().copied().collect::<Vec<_>>(), [0x8000_3000]);
        assert_eq!(positions().get(), (0x8000_3000, 0x8000_3004));
        // The next run on the same thread starts from nothing.
        let mut next = Ctx::new(Memory::new(0x10000));
        next.mem.write_u32(0x8000_4000, 0x03E0_0008);
        start(&mut next, Box::new(|_, a| Some((a, a + 8))), images.clone());
        assert!(seen().is_empty());
        assert_eq!(positions().get(), (0, 0));
        next.r[31] = sx32(0x8000_0F00);
        next.call(0x8000_4000);
        assert_eq!(seen().keys().copied().collect::<Vec<_>>(), [0x8000_4000]);
        assert_eq!(positions().get().0, 0, "plain RAM only");
        std::fs::remove_dir_all(images).unwrap();
    }
}
