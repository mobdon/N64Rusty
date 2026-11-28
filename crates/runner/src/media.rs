//! The default devices for runs: graphics tasks go through the display-list
//! interpreter (chosen finished frames are rendered off screen to PNG) and
//! audio tasks through the audio command interpreter (output optionally
//! recorded to a WAV file). Nothing opens a window or plays sound.

use std::collections::HashSet;
use std::fs::File;
use std::io::BufWriter;
use std::panic::{self, AssertUnwindSafe};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use n64rusty_audio::{AudioRsp, Wav};
use n64rusty_gfx::{write_png, Frame, Gpu, Image, Interpreter, Readback, RenderError, Renderer};
use n64rusty_host::script::Player;
use n64rusty_runtime::Ctx;

use crate::devices::{Devices, Pad};

/// `OSTask.t.type` of a graphics task.
pub(crate) const TASK_GFX: u32 = 1;
/// `OSTask.t.type` of an audio task.
const TASK_AUDIO: u32 = 2;
/// Picture decode (inverse DCT and colour conversion of JPEG blocks).
const TASK_JPEG: u32 = 4;
/// Offset of `OSTask.t.data_ptr`: the display list or audio command list.
const TASK_DATA_PTR: u32 = 0x30;
/// Offset of `OSTask.t.data_size`.
const TASK_DATA_SIZE: u32 = 0x34;
/// Offset of the microcode data pointer in the task.
const TASK_UCODE_DATA: u32 = 0x18;
/// The address bits the RSP's DMA engine sees (16 MiB of RAM).
const SP_ADDR_MASK: u32 = 0x00FF_FFFF;
/// Bytes of microcode data searched for its name.
const UCODE_NAME_SEARCH: usize = 0x800;
/// The audio interface's length register takes 18 bits, in 8-byte steps.
const AI_LEN_MASK: u32 = 0x3_FFF8;

/// The name a microcode carries in its data at `data` ("RSP ... ucode"
/// text), if there is one in its first 2 KiB.
fn ucode_name(mem: &n64rusty_runtime::Memory, data: u32) -> Option<String> {
    let at = (mem.kseg0(data) & SP_ADDR_MASK) as usize;
    let d = mem
        .bytes()
        .get(at..(at + UCODE_NAME_SEARCH).min(mem.bytes().len()))?;
    let k = d.windows(4).position(|w| w == b"RSP ")?;
    let text: String = d[k..]
        .iter()
        .take_while(|b| (0x20..0x7F).contains(*b))
        .map(|&b| b as char)
        .collect();
    Some(text.trim_end().to_string())
}

/// The default devices: graphics and audio interpreters, optional PNG
/// capture and WAV recording, one controller with nothing pressed.
pub struct Media {
    /// Scripted controller input, if any.
    input: Option<Player>,
    /// Ports the script uses (port 1 is always plugged in).
    ports: [bool; 4],
    retrace: u64,
    sound: AudioRsp,
    /// Where to record, and the recording once the first buffer arrives.
    /// (The audio crate's player can also drive speakers, which is not
    /// `Send` everywhere and never wanted here.)
    wav_path: Option<PathBuf>,
    wav: Option<Wav<BufWriter<File>>>,
    rate: u32,
    audio_tasks: u64,
    audio_buffers: u64,
    /// Set when the audio interpreter stopped on a command it lacks; audio
    /// tasks are skipped from then on so the game keeps running.
    audio_failed: Option<String>,
    /// Set when the WAV recording failed: only the recording stops.
    recording_failed: Option<String>,
    gfx: Interpreter,
    capture: Option<PathBuf>,
    every: u64,
    /// Saved frames are this many times the game's resolution.
    scale: u32,
    /// Saved frames are 16:9 widescreen.
    wide: bool,
    /// Also save the picture half-way from the frame before each saved one,
    /// as a high refresh rate window would show it.
    between: bool,
    /// Per-game HUD areas for widescreen and the RAM word (address, value)
    /// that must match for them to apply (see `WindowConfig::hud`).
    hud: Vec<[f32; 5]>,
    hud_when: Option<[u32; 2]>,
    /// The frame before the next one to save, kept when `between` is set.
    prev: Option<Frame>,
    /// The device every renderer of the run draws on.
    gpu: SharedGpu,
    renderer: Option<Renderer>,
    renderer_failed: bool,
    tasks: u64,
    /// The last graphics task's display list, for the report.
    last_dl: u32,
    errors: u64,
    first_error: Option<String>,
    swaps: u64,
    saved: Vec<PathBuf>,
    last: Option<(u64, usize, usize)>,
    warnings: Vec<String>,
    /// Sizes of drawn images already warned about as not read back.
    readback_warned: HashSet<(u32, u32)>,
    /// Where each finished frame goes for a live window, if anywhere.
    shown: Option<Arc<Mutex<Option<Frame>>>>,
    /// With `N64RUSTY_PROFILE=n`, a profile line every n shown frames.
    profile: Option<Profile>,
    /// The game's own RAM size, which RSP tasks may write (the mods' RAM
    /// lies above it).
    game_ram: usize,
}

/// Host time per part of a run, for the profile line.
struct Profile {
    every: u64,
    start: Instant,
    frames: u64,
    dl_us: u64,
    audio_us: u64,
    render_us: u64,
    png_us: u64,
}

/// `N64RUSTY_PROFILE=n`: a profile line every n pictures (120 when n is not
/// a number, at least 1), or none when it is not set.
pub(crate) fn profile_every<T: std::str::FromStr + Ord + From<u8>>() -> Option<T> {
    let v = std::env::var("N64RUSTY_PROFILE").ok()?;
    Some(v.parse().unwrap_or(T::from(120)).max(T::from(1)))
}

/// Whole left/right frames of the big-endian 16-bit samples in the audio
/// buffer of `len` bytes at `addr`. The address and length come from the
/// game: both are cut as the audio interface cuts them (8-byte aligned, at
/// most 18 bits of length).
pub(crate) fn samples(ctx: &Ctx, addr: u32, len: u32) -> Vec<i16> {
    let addr = addr & !7;
    (0..(len & AI_LEN_MASK) / 2)
        .map(|i| ctx.mem.read_u16(addr.wrapping_add(2 * i)) as i16)
        .collect()
}

/// A run's graphics device, opened on first use and shared by all its
/// renderers (the window's too, see `live::pair`), so a run opens one.
pub(crate) type SharedGpu = Arc<OnceLock<Gpu>>;

/// The device of `gpu`, opened if it is not yet. A failure is not kept, so
/// a later call (a resumed window, say) tries again.
pub(crate) fn open_gpu(gpu: &SharedGpu) -> Result<&Gpu, String> {
    if let Some(g) = gpu.get() {
        return Ok(g);
    }
    let g = Gpu::open().map_err(|e| e.to_string())?;
    Ok(gpu.get_or_init(|| g))
}

/// The off-screen renderer, made on first use on `gpu` (and then set up by
/// `setup`). When one cannot be made, says so once, with `lost` naming what
/// is not done without it, and gives none from then on.
fn renderer_on_demand<'a>(
    renderer: &'a mut Option<Renderer>,
    failed: &mut bool,
    gpu: &SharedGpu,
    lost: &str,
    setup: impl FnOnce(&mut Renderer),
) -> Option<&'a mut Renderer> {
    if renderer.is_none() && !*failed {
        match open_gpu(gpu) {
            Ok(g) => {
                let mut r = Renderer::on(g);
                setup(&mut r);
                *renderer = Some(r);
            }
            Err(e) => {
                eprintln!("warning: no off-screen renderer, {lost}: {e}");
                *failed = true;
            }
        }
    }
    renderer.as_mut()
}

impl Profile {
    fn from_env() -> Option<Profile> {
        let every: u64 = profile_every()?;
        Some(Profile {
            every,
            start: Instant::now(),
            frames: 0,
            dl_us: 0,
            audio_us: 0,
            render_us: 0,
            png_us: 0,
        })
    }
}

/// One line on where a renderer's time went, per picture.
pub(crate) fn render_line(s: &n64rusty_gfx::Stats) -> String {
    let n = u64::from(s.frames.max(1));
    let ms = |us: u64| us as f64 / n as f64 / 1000.0;
    format!(
        "render {:.2} ms (record {:.2}, of it textures {:.2}; submit+wait {:.2}), draws {}, textures uploaded {} ({} KB) per picture",
        ms(s.record_us + s.submit_us),
        ms(s.record_us),
        ms(s.upload_us),
        ms(s.submit_us),
        s.draws / n,
        s.textures_new / n,
        s.texture_bytes / n / 1024,
    )
}

impl Media {
    /// Saves every `every`-th finished frame to `capture` and records the
    /// sound to `wav`, when given. `n_audio` selects the audio command set
    /// of the alternative audio library. `input` is a controller script
    /// (`frame port buttons x y` lines; see `n64rusty_host::script`), read
    /// against retrace numbers.
    pub fn new(
        capture: Option<PathBuf>,
        every: u64,
        wav: Option<PathBuf>,
        n_audio: bool,
        input: Option<Vec<n64rusty_host::script::Event>>,
    ) -> Self {
        let mut ports = [true, false, false, false];
        for e in input.iter().flatten() {
            ports[e.port] = true;
        }
        Media {
            input: input.map(Player::new),
            ports,
            retrace: 0,
            sound: if n_audio {
                AudioRsp::n_audio()
            } else {
                AudioRsp::new()
            },
            wav_path: wav,
            wav: None,
            rate: 0,
            audio_tasks: 0,
            audio_buffers: 0,
            audio_failed: None,
            recording_failed: None,
            gfx: Interpreter::new(),
            capture,
            every: every.max(1),
            scale: 1,
            wide: false,
            between: false,
            hud: Vec::new(),
            hud_when: None,
            prev: None,
            gpu: SharedGpu::default(),
            renderer: None,
            renderer_failed: false,
            tasks: 0,
            last_dl: 0,
            errors: 0,
            first_error: None,
            swaps: 0,
            saved: Vec::new(),
            last: None,
            warnings: Vec::new(),
            readback_warned: HashSet::new(),
            shown: None,
            profile: Profile::from_env(),
            game_ram: crate::RAM_SIZE,
        }
    }

    /// Lets RSP tasks write the first `bytes` of RAM, the game's own (by
    /// default [`crate::RAM_SIZE`]).
    pub fn with_game_ram(mut self, bytes: usize) -> Self {
        self.game_ram = bytes;
        self
    }

    /// Saves frames at `scale` times the game's resolution (1 to 8).
    pub fn with_scale(mut self, scale: u32) -> Self {
        self.scale = scale.clamp(1, 8);
        self
    }

    /// Saves frames 16:9 wide, as the window's widescreen option draws them.
    pub fn with_widescreen(mut self, on: bool) -> Self {
        self.wide = on;
        self
    }

    /// Forgets a drawn picture once it has not been drawn into for `n`
    /// frames (see `Interpreter::set_readback_frames`).
    pub fn with_readback_frames(mut self, n: Option<u32>) -> Self {
        self.gfx.set_readback_frames(n);
        self
    }

    /// Uses the `n_audio` command set with one game's stream commands (see
    /// `AudioRsp::n_audio_streams`).
    pub fn with_audio_streams(mut self, on: bool) -> Self {
        if on {
            self.sound = AudioRsp::n_audio_streams();
        }
        self
    }

    /// Also saves `frame_<n>_half.png`: half-way from frame n-1 to frame n.
    pub fn with_between(mut self, on: bool) -> Self {
        self.between = on;
        self
    }

    /// HUD areas kept at the edges in widescreen, used while the RAM word
    /// in `when` (address, value) matches, or always without one.
    pub fn with_hud(mut self, hud: Vec<[f32; 5]>, when: Option<[u32; 2]>) -> Self {
        self.hud = hud;
        self.hud_when = when;
        self
    }

    /// The device this run's renderers draw on, for a window to share.
    pub(crate) fn gpu(&self) -> SharedGpu {
        self.gpu.clone()
    }

    /// Hands every finished frame to `slot`, replacing one not yet taken.
    pub fn show_frames(&mut self, slot: Arc<Mutex<Option<Frame>>>) {
        self.shown = Some(slot);
    }

    fn save(&mut self, frame: u64, f: &Frame) {
        let prev = self.prev.take();
        self.save_as(&format!("frame_{frame:05}.png"), f, None);
        if let Some(p) = prev {
            self.save_as(&format!("frame_{frame:05}_half.png"), f, Some(&p));
        }
    }

    /// Renders `f` (half-way from `prev`, if given) and saves it as `name`.
    fn save_as(&mut self, name: &str, f: &Frame, prev: Option<&Frame>) {
        let Some(dir) = self.capture.clone() else {
            return;
        };
        let wide = self.wide;
        let Some(r) = renderer_on_demand(
            &mut self.renderer,
            &mut self.renderer_failed,
            &self.gpu,
            "frames are not saved",
            |r| r.set_widescreen(wide),
        ) else {
            return;
        };
        let (mut w, h) = (f.width.max(1) * self.scale, f.height() * self.scale);
        if self.wide {
            w = (h * 16 / 9).max(w);
        }
        let t0 = Instant::now();
        let img = match prev {
            Some(p) => r.render_between(p, f, 0.5, w, h),
            None => r.render(f, w, h),
        };
        let t1 = Instant::now();
        let result = img.map_err(|e| e.to_string()).and_then(|img| {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(name);
            write_png(&path, &img).map_err(|e| e.to_string())?;
            Ok(path)
        });
        if let Some(p) = &mut self.profile {
            p.render_us += (t1 - t0).as_micros() as u64;
            p.png_us += t1.elapsed().as_micros() as u64;
        }
        match result {
            Ok(p) => self.saved.push(p),
            Err(e) => eprintln!("warning: {name} not saved: {e}"),
        }
    }

    /// Counts a shown frame and prints the profile line when one is due.
    fn profile_frame(&mut self) {
        let Some(p) = &mut self.profile else { return };
        p.frames += 1;
        if p.frames < p.every {
            return;
        }
        let n = p.frames as f64;
        let ms = |us: u64| us as f64 / n / 1000.0;
        let wall = p.start.elapsed().as_micros() as u64;
        let other = wall.saturating_sub(p.dl_us + p.audio_us + p.render_us + p.png_us);
        let mut line = format!(
            "profile at frame {}: {:.2} ms/frame = guest {:.2} + display lists {:.2} + audio {:.2} + capture render {:.2} + png {:.2}",
            self.swaps,
            ms(wall),
            ms(other),
            ms(p.dl_us),
            ms(p.audio_us),
            ms(p.render_us),
            ms(p.png_us),
        );
        if let Some(r) = self.renderer.as_mut() {
            line.push_str("; ");
            line.push_str(&render_line(&r.take_stats()));
        }
        eprintln!("{line}");
        *p = Profile {
            every: p.every,
            ..Profile::from_env().expect("profiling is on")
        };
    }
}

/// Draws colour images the game reads back, on the off-screen renderer
/// (made on first use), at the game's own resolution.
struct GpuReadback<'a> {
    renderer: &'a mut Option<Renderer>,
    failed: &'a mut bool,
    gpu: &'a SharedGpu,
    /// Sizes already warned about as not read back.
    warned: &'a mut HashSet<(u32, u32)>,
    /// Widescreen setting of saved frames, restored after each read.
    wide: bool,
}

impl Readback for GpuReadback<'_> {
    fn read(&mut self, frame: &Frame, image: u32, width: u32, height: u32) -> Option<Vec<u8>> {
        let r = renderer_on_demand(
            self.renderer,
            self.failed,
            self.gpu,
            "drawn images are not read back",
            |_| {},
        )?;
        // The interpreter hands the frame over already naming the image;
        // a copy only for one that does not.
        let named = (frame.width, frame.color_image, frame.image_height) == (width, image, height);
        let renamed;
        let f = if named {
            frame
        } else {
            renamed = Frame {
                width,
                color_image: image,
                image_height: height,
                ..frame.clone()
            };
            &renamed
        };
        r.set_widescreen(false);
        let img = r.render(f, width, height);
        r.set_widescreen(self.wide);
        readback_pixels(img, width, height, self.warned)
    }
}

/// The pixels of a drawn image, or none after a warning, given once per
/// size in `warned`, saying why it could not be read back.
fn readback_pixels(
    img: Result<Image, RenderError>,
    width: u32,
    height: u32,
    warned: &mut HashSet<(u32, u32)>,
) -> Option<Vec<u8>> {
    match img {
        Ok(i) => Some(i.rgba),
        Err(e) => {
            if warned.insert((width, height)) {
                eprintln!("warning: drawn image {width}x{height} not read back: {e}");
            }
            None
        }
    }
}

/// The message of a caught panic.
fn panic_text(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<String>()
        .cloned()
        .or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()))
        .unwrap_or_default()
}

impl Media {
    /// Runs the audio task at `task`, unless an earlier one stopped audio.
    fn run_audio_task(&mut self, ctx: &mut Ctx, task: u32) {
        if self.audio_failed.is_some() {
            return;
        }
        self.audio_tasks += 1;
        let list = ctx.mem.read_u32(task + TASK_DATA_PTR);
        let len = ctx.mem.read_u32(task + TASK_DATA_SIZE);
        self.sound
            .set_microcode_data(ctx.mem.read_u32(task + TASK_UCODE_DATA));
        let (sound, mem) = (&mut self.sound, &mut ctx.mem);
        let t0 = Instant::now();
        if let Err(e) = panic::catch_unwind(AssertUnwindSafe(|| sound.run(mem, list, len))) {
            // The task's microcode name and first commands, to tell
            // which command set the game uses.
            let data = ctx.mem.read_u32(task + TASK_UCODE_DATA);
            let name = ucode_name(&ctx.mem, data).unwrap_or_default();
            let words: Vec<String> = (0..len.min(64) / 4)
                .map(|k| format!("{:08x}", ctx.mem.read_u32(list + 4 * k)))
                .collect();
            self.audio_failed = Some(format!(
                "{}\n    task {task:#010x}, microcode data {data:#010x} {name:?}, \
                 list {list:#010x} ({len} bytes): {}",
                panic_text(&*e),
                words.join(" ")
            ));
        }
        if let Some(p) = &mut self.profile {
            p.audio_us += t0.elapsed().as_micros() as u64;
        }
    }

    /// Runs the graphics task at `task` through the display-list
    /// interpreter, reading drawn images back on the GPU.
    fn run_gfx_task(&mut self, ctx: &mut Ctx, task: u32) {
        self.tasks += 1;
        let dl = ctx.mem.read_u32(task + TASK_DATA_PTR);
        self.last_dl = dl;
        // The microcode names itself in its data: the command set follows.
        let data = ctx.mem.read_u32(task + TASK_UCODE_DATA);
        self.gfx
            .set_microcode_data(Some(ctx.mem.kseg0(data) & SP_ADDR_MASK));
        // A panic inside the interpreter counts as an error for that task;
        // the game keeps running.
        let (gfx, bytes) = (&mut self.gfx, ctx.mem.bytes_mut());
        let mut rb = GpuReadback {
            renderer: &mut self.renderer,
            failed: &mut self.renderer_failed,
            gpu: &self.gpu,
            warned: &mut self.readback_warned,
            wide: self.wide,
        };
        let run = || gfx.run_readback(bytes, dl, &mut rb);
        let t0 = Instant::now();
        let error = match panic::catch_unwind(AssertUnwindSafe(run)) {
            Ok(Ok(())) => None,
            Ok(Err(e)) => Some(e.to_string()),
            Err(p) => Some(format!("interpreter panicked: {}", panic_text(&*p))),
        };
        if let Some(p) = &mut self.profile {
            p.dl_us += t0.elapsed().as_micros() as u64;
        }
        if let Some(e) = error {
            self.errors += 1;
            self.first_error.get_or_insert(e);
        }
    }
}

impl Devices for Media {
    fn rsp_task(&mut self, ctx: &mut Ctx, task: u32) {
        match ctx.mem.read_u32(task) {
            TASK_AUDIO => self.run_audio_task(ctx, task),
            TASK_JPEG => {
                let data = ctx.mem.read_u32(task + TASK_DATA_PTR);
                if data != 0 {
                    crate::jpeg::run(&mut ctx.mem, data, self.game_ram);
                }
            }
            TASK_GFX => self.run_gfx_task(ctx, task),
            _ => {}
        }
    }

    fn audio(&mut self, ctx: &Ctx, addr: u32, len: u32) {
        self.audio_buffers += 1;
        let Some(path) = &self.wav_path else {
            return;
        };
        // The interface plays nothing before osAiSetFrequency sets its
        // rate (libultra's DAC rate), and a WAV header needs one: the
        // recording opens with the first buffer after that.
        if self.rate == 0 {
            return;
        }
        let samples = samples(ctx, addr, len);
        let result = (|| {
            if self.wav.is_none() {
                self.wav = Some(Wav::new(BufWriter::new(File::create(path)?), self.rate)?);
            }
            self.wav.as_mut().map_or(Ok(()), |w| w.write(&samples))
        })();
        if let Err(e) = result {
            self.recording_failed
                .get_or_insert_with(|| format!("{}: {e}", path.display()));
            self.wav_path = None;
        }
    }

    fn audio_rate(&mut self, hz: u32) {
        self.rate = hz;
    }

    fn retrace(&mut self, frame: u64, _framebuffer: u32) {
        self.retrace = frame;
    }

    fn pads(&mut self) -> [Pad; 4] {
        let held = match self.input.as_mut() {
            Some(p) => p.pads_at(self.retrace),
            None => Default::default(),
        };
        std::array::from_fn(|i| Pad {
            connected: self.ports[i],
            buttons: held[i].buttons,
            stick_x: held[i].x,
            stick_y: held[i].y,
        })
    }

    fn swap_buffer(&mut self, ctx: &Ctx, frame: u64, _framebuffer: u32) {
        let mut f = self.gfx.take_frame();
        if self.hud_when.is_none_or(|[a, v]| ctx.mem.read_u32(a) == v) {
            f.hud = self.hud.clone();
        }
        self.swaps += 1;
        self.last = Some((frame, f.draws().count(), f.textures.len()));
        for w in &f.warnings {
            if self.warnings.len() < 20 && !self.warnings.contains(w) {
                self.warnings.push(w.clone());
            }
        }
        if self.swaps.is_multiple_of(self.every) {
            self.save(frame, &f);
        }
        if self.between && self.capture.is_some() && (self.swaps + 1).is_multiple_of(self.every) {
            self.prev = Some(f.clone());
        }
        if let Some(slot) = &self.shown {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
        }
        self.profile_frame();
    }

    fn summary(&mut self) -> String {
        let mut s = format!(
            "graphics: {} tasks, {} frames shown, {} interpreter errors\n",
            self.tasks, self.swaps, self.errors
        );
        if let Some(e) = &self.first_error {
            s.push_str(&format!("  first error: {e}\n"));
        }
        if let Some((frame, draws, textures)) = self.last {
            s.push_str(&format!(
                "  last frame shown at retrace {frame}: {draws} draws, {textures} textures\n"
            ));
            s.push_str(&format!("  last display list at {:#010x}\n", self.last_dl));
        }
        for w in &self.warnings {
            s.push_str(&format!("  skipped: {w}\n"));
        }
        s.push_str(&format!(
            "audio: {} tasks, {} buffers at {} Hz\n",
            self.audio_tasks, self.audio_buffers, self.rate
        ));
        if let Some(e) = &self.audio_failed {
            s.push_str(&format!("  audio stopped: {e}\n"));
        }
        if let Some(e) = &self.recording_failed {
            s.push_str(&format!("  recording stopped: {e}\n"));
        }
        if let Some(Err(e)) = self.wav.take().map(|w| w.finish()) {
            s.push_str(&format!("  recording not finished: {e}\n"));
        }
        for p in &self.saved {
            s.push_str(&format!("  saved {}\n", p.display()));
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_drawn_image_that_cannot_be_read_back_is_warned_about_once_per_size() {
        let mut warned = HashSet::new();
        let bad = || Err(RenderError::Size("too big".into()));
        assert_eq!(readback_pixels(bad(), 9000, 1, &mut warned), None);
        assert_eq!(readback_pixels(bad(), 9000, 1, &mut warned), None);
        assert_eq!(readback_pixels(bad(), 1, 9000, &mut warned), None);
        assert_eq!(warned.len(), 2, "one warning per size");
        let ok = Image {
            width: 1,
            height: 1,
            rgba: vec![1, 2, 3, 4],
        };
        let pixels = readback_pixels(Ok(ok), 1, 1, &mut warned);
        assert_eq!(pixels, Some(vec![1, 2, 3, 4]));
    }

    #[test]
    fn script_drives_the_pads_by_retrace() {
        let events =
            n64rusty_host::script::parse("0 1 - 0 0\n10 1 START 0 0\n12 2 A 40 -20\n").unwrap();
        let mut m = Media::new(None, 60, None, false, Some(events));
        m.retrace(5, 0);
        let p = m.pads();
        assert!(p[0].connected && p[1].connected && !p[2].connected);
        assert_eq!(p[0].buttons, 0);
        m.retrace(12, 0);
        let p = m.pads();
        assert_eq!(p[0].buttons, n64rusty_host::pad::button::START);
        assert_eq!(
            (p[1].buttons, p[1].stick_x, p[1].stick_y),
            (n64rusty_host::pad::button::A, 40, -20)
        );
    }

    #[test]
    fn a_recording_starts_once_the_game_sets_its_audio_rate() {
        const RATE: u32 = 32000;
        const BUFFER: u32 = 0x8000_0100;
        let path = std::env::temp_dir().join(format!("n64rusty-wav-{}.wav", std::process::id()));
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        for k in 0..4 {
            c.mem.write_u16(BUFFER + 2 * k, 0x1111 * (k as u16 + 1));
        }
        let mut m = Media::new(None, 60, Some(path.clone()), false, None);
        // A buffer before the rate is set: nothing to record yet.
        m.audio(&c, BUFFER, 8);
        m.audio_rate(RATE);
        m.audio(&c, BUFFER, 8);
        let summary = m.summary();
        let wav = std::fs::read(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(!summary.contains("recording"), "{summary}");
        assert_eq!(m.audio_failed, None);
        assert_eq!(wav[24..28], RATE.to_le_bytes(), "the rate in the header");
        assert_eq!(
            wav.len(),
            44 + 8,
            "the header and the one buffer after the rate"
        );
        assert_eq!(wav[44..46], 0x1111u16.to_le_bytes());
    }

    #[test]
    fn a_failed_recording_stops_only_the_recording() {
        const TASK: u32 = 0x8000_0200;
        let path = std::env::temp_dir()
            .join(format!("n64rusty-no-such-folder-{}", std::process::id()))
            .join("out.wav");
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(0x1000));
        // An audio task with an empty command list.
        c.mem.write_u32(TASK, TASK_AUDIO);
        c.mem.write_u32(TASK + TASK_DATA_PTR, 0x8000_0400);
        let mut m = Media::new(None, 60, Some(path), false, None);
        m.audio_rate(32000);
        m.audio(&c, 0x8000_0100, 8);
        assert!(m.recording_failed.is_some());
        m.rsp_task(&mut c, TASK);
        assert_eq!(m.audio_tasks, 1, "audio still runs");
        assert_eq!(m.audio_failed, None);
        assert!(m.summary().contains("recording stopped"));
    }

    #[test]
    fn an_audio_buffer_is_cut_as_the_interface_cuts_it() {
        let c = Ctx::new(n64rusty_runtime::Memory::new(0x8_0000));
        let got = samples(&c, 0x8000_0001, u32::MAX);
        assert_eq!(got.len(), (AI_LEN_MASK / 2) as usize);
    }

    #[test]
    fn no_script_means_one_idle_controller() {
        let mut m = Media::new(None, 60, None, false, None);
        let p = m.pads();
        assert!(p[0].connected && !p[1].connected);
        assert_eq!(p[0].buttons, 0);
    }
}
