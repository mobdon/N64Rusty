//! Mods: shared libraries in the `mods` folder next to the program (see
//! `n64rusty-mod-api`). Each one checks the ROM hash itself; one built for
//! another API version is skipped.

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::Mutex;

use n64rusty_mod_api::{Api, Hook, HookWith, HANDOFF_MAX, INSTALL, VERSION, VERSION_FN};
use n64rusty_runtime::Ctx;

/// Mod hooks by the guest address they replace, in load order: the last
/// runs first, and its `call_original` reaches the one before.
static HOOKS: Mutex<Option<HashMap<u32, Vec<ModHook>>>> = Mutex::new(None);

/// A mod's hook, with the data it was set with if any; the data is kept as
/// an address so [`HOOKS`] stays `Send`.
#[derive(Clone, Copy)]
enum ModHook {
    Plain(Hook),
    With(HookWith, usize),
}

impl ModHook {
    fn run(self, c: *mut c_void) {
        match self {
            ModHook::Plain(h) => h(c),
            ModHook::With(h, data) => h(c, data as *mut c_void),
        }
    }
}

thread_local! {
    /// The hooked calls running on this thread: the address and which of
    /// its hooks is running. A guest call into the same address again
    /// pushes its own entry, so its chain starts from the last hook.
    static STACK: RefCell<Vec<(u32, usize)>> = const { RefCell::new(Vec::new()) };
}

/// What a mod passed to [`switch_game`], for the next game's mods.
static NEXT_HANDOFF: Mutex<Option<Vec<u8>>> = Mutex::new(None);
/// What the game played before passed on: this run's [`handoff`].
static HANDOFF: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// What a hooked address ran before the mods: a replaced system routine.
static REPLACED: Mutex<Option<HashMap<u32, n64rusty_runtime::GuestFn>>> = Mutex::new(None);

/// ROMs handed to mods by [`find_rom`], by SHA-256: each read once and kept
/// until the program ends, so every call for it gets the same bytes. They
/// are never freed, not even when the next game starts: a stopped run's
/// thread may still be inside a hook reading them (`os::stop` gives up on a
/// guest loop that makes no calls). A global because the mod API's
/// functions are plain `extern "C"` ones.
static FOUND_ROMS: Mutex<Option<HashMap<String, &'static [u8]>>> = Mutex::new(None);

/// The mods turned on, loaded; the `mods` folder is made if missing, so
/// players can find it.
pub fn load() -> Vec<(String, libloading::Library)> {
    if let Some(dir) = n64rusty_host::menu::mods_dir() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut libs = Vec::new();
    for (path, on) in n64rusty_host::menu::mods() {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        if !on {
            continue;
        }
        let path = runnable(&path);
        // SAFETY: a mod is code the player chose to put in the mods folder.
        let lib = match unsafe { libloading::Library::new(&path) } {
            Ok(l) => l,
            Err(e) => {
                eprintln!("warning: mod {name}: {e}");
                continue;
            }
        };
        // SAFETY: the mod API's documented signature.
        let v = unsafe { lib.get::<extern "C" fn() -> u32>(VERSION_FN) }.map(|f| f());
        if v.ok() != Some(VERSION) {
            eprintln!("warning: mod {name} is for another player version; skipped");
            continue;
        }
        libs.push((name, lib));
    }
    libs
}

/// Where the mod at `path` is loaded from: a fresh copy for each game the
/// program plays. Loading the same file again would hand back the copy
/// already loaded, with its statics still set up for the game before
/// (its RAM among them), and writing over a loaded file breaks its code.
/// On Android the copy also has to be in the app's own folder: code cannot
/// run from the shared folder the mods are put in.
fn runnable(path: &std::path::Path) -> std::path::PathBuf {
    // Kept for the whole program on purpose: each game it plays needs copies
    // under new names, and only its first load clears earlier processes' copies.
    static LOADS: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
    #[cfg(target_os = "android")]
    let dir = n64rusty_host::android::private_dir().map(|d| d.join("mods"));
    #[cfg(not(target_os = "android"))]
    let dir = Some(std::env::temp_dir().join("n64rusty-mods"));
    let (Some(dir), Some(name)) = (dir, path.file_name()) else {
        return path.to_path_buf();
    };
    let n = LOADS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    if n == 0 {
        // Copies from earlier runs; any still loaded somewhere stay.
        for old in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let _ = std::fs::remove_file(old.path());
        }
    }
    let copy = dir.join(format!(
        "{}-{n}-{}",
        std::process::id(),
        name.to_string_lossy()
    ));
    match std::fs::create_dir_all(&dir).and_then(|()| std::fs::copy(path, &copy)) {
        Ok(_) => copy,
        Err(e) => {
            eprintln!(
                "warning: mod {}: no fresh copy in {} ({e}), so it is loaded from where it is; \
                 a second game in this program would get the copy already loaded",
                path.display(),
                dir.display()
            );
            path.to_path_buf()
        }
    }
}

/// The ROM with SHA-256 `sha`, read the first time it is asked for and the
/// same bytes every time after (see [`FOUND_ROMS`]).
fn found_rom(sha: &str) -> Option<&'static [u8]> {
    let mut found = FOUND_ROMS.lock().unwrap_or_else(|e| e.into_inner());
    let found = found.get_or_insert_with(HashMap::new);
    if let Some(&rom) = found.get(sha) {
        return Some(rom);
    }
    let rom: &'static [u8] = crate::find_rom(sha)?.leak();
    found.insert(sha.to_string(), rom);
    Some(rom)
}

/// The mod API's `find_rom`: each ROM is read once per program and stays
/// valid for the whole run, as the API promises (see [`found_rom`]).
extern "C" fn find_rom(sha: *const u8, sha_len: usize, len: *mut usize) -> *const u8 {
    // SAFETY: the mod passes a string it owns.
    let sha = unsafe { std::slice::from_raw_parts(sha, sha_len) };
    match std::str::from_utf8(sha).ok().and_then(found_rom) {
        Some(rom) => {
            // SAFETY: the mod passes somewhere to write the length.
            unsafe { *len = rom.len() };
            rom.as_ptr()
        }
        None => std::ptr::null(),
    }
}

extern "C" fn switch_game(
    sha: *const u8,
    sha_len: usize,
    data: *const u8,
    data_len: usize,
) -> bool {
    // The documented limit holds for a mod that calls the raw field too,
    // not only through `Api::switch_game`.
    if data_len > HANDOFF_MAX {
        eprintln!("warning: mod switch: {data_len} bytes of handoff data, more than {HANDOFF_MAX}");
        return false;
    }
    // SAFETY: the mod passes a string and bytes it owns.
    let (sha, data) = unsafe {
        (
            std::slice::from_raw_parts(sha, sha_len),
            std::slice::from_raw_parts(data, data_len),
        )
    };
    let Ok(sha) = std::str::from_utf8(sha) else {
        eprintln!("warning: mod switch: the SHA-256 given is not UTF-8 text");
        return false;
    };
    let Some((path, _)) = crate::find_rom_path(sha) else {
        eprintln!("warning: mod switch: no ROM with SHA-256 {sha}");
        return false;
    };
    println!("switch to {}", path.display());
    *NEXT_HANDOFF.lock().unwrap() = Some(data.to_vec());
    if crate::os::plays_in_window() {
        // The window stops the game, as for a ROM picked in its menu.
        n64rusty_host::one_window::request(n64rusty_host::one_window::Next::Rom(path));
    } else {
        crate::os::stop();
    }
    true
}

extern "C" fn handoff(len: *mut usize) -> *const u8 {
    match HANDOFF.lock().unwrap().as_ref() {
        Some(h) => {
            // SAFETY: the mod passes somewhere to write the length.
            unsafe { *len = h.len() };
            // Kept until the next game's install, so valid for the run.
            h.as_ptr()
        }
        None => std::ptr::null(),
    }
}

extern "C" fn set_override(addr: u32, hook: Hook) {
    add_hook(addr, ModHook::Plain(hook));
}

extern "C" fn set_override_with(addr: u32, hook: HookWith, data: *mut c_void) {
    add_hook(addr, ModHook::With(hook, data as usize));
}

fn add_hook(addr: u32, hook: ModHook) {
    HOOKS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .entry(addr)
        .or_default()
        .push(hook);
}

/// The hooks on `addr`, copied: hooks call back in here.
fn chain(addr: u32) -> Vec<ModHook> {
    HOOKS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|h| h.get(&addr).cloned())
        .unwrap_or_default()
}

fn ctx(c: *mut c_void) -> &'static mut Ctx {
    // SAFETY: hooks only get the context the player handed them.
    unsafe { &mut *(c as *mut Ctx) }
}

/// From a hook on `addr`: the hook loaded before it, else the game's own.
extern "C" fn call_original(c: *mut c_void, addr: u32) {
    let below = STACK.with_borrow_mut(|s| match s.last_mut() {
        Some((a, i)) if *a == addr && *i > 0 => {
            *i -= 1;
            Some(*i)
        }
        _ => None,
    });
    let Some(i) = below else {
        return original(ctx(c), addr);
    };
    chain(addr)[i].run(c);
    // Back to the calling hook, which may call the original again.
    STACK.with_borrow_mut(|s| {
        if let Some(top) = s.last_mut() {
            top.1 = i + 1;
        }
    });
}

/// Runs what `addr` ran before the mods hooked it.
fn original(c: &mut Ctx, addr: u32) {
    let replaced = REPLACED
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|r| r.get(&addr).copied());
    match replaced {
        Some(f) => f(c),
        None => c.call_original(addr),
    }
}

extern "C" fn regs(c: *mut c_void) -> *mut u64 {
    ctx(c).r.as_mut_ptr()
}

/// The override every mod hook goes through.
fn dispatch(c: &mut Ctx) {
    let addr = c.last_call();
    let hooks = chain(addr);
    let Some(&last) = hooks.last() else {
        return original(c, addr);
    };
    STACK.with_borrow_mut(|s| s.push((addr, hooks.len() - 1)));
    last.run(c as *mut Ctx as *mut c_void);
    STACK.with_borrow_mut(|s| s.pop());
}

/// Routes every hooked address through `dispatch`; a hook on a replaced
/// system routine wraps the replacement, so this runs after those are in.
pub fn route(c: &mut Ctx) {
    for a in hooked().into_keys() {
        if let Some(f) = c.override_at(a) {
            REPLACED
                .lock()
                .unwrap()
                .get_or_insert_with(HashMap::new)
                .insert(a, f);
        }
        c.set_override(a, dispatch);
    }
}

/// The hooked addresses, with how many hooks each has.
fn hooked() -> HashMap<u32, usize> {
    HOOKS
        .lock()
        .unwrap()
        .iter()
        .flatten()
        .map(|(a, h)| (*a, h.len()))
        .collect()
}

/// Drops hooks set since `before` was taken.
fn drop_hooks_since(before: &HashMap<u32, usize>) {
    if let Some(h) = HOOKS.lock().unwrap().as_mut() {
        for (a, hooks) in h.iter_mut() {
            hooks.truncate(before.get(a).copied().unwrap_or(0));
        }
        h.retain(|_, hooks| !hooks.is_empty());
    }
}

/// Runs each mod's install; keeps the active ones loaded for the run.
pub fn install(
    libs: Vec<(String, libloading::Library)>,
    c: &mut Ctx,
    cart: &mut Vec<u8>,
    sha256: &'static str,
) {
    // Hooks of the game played before in this program are not this game's.
    *HOOKS.lock().unwrap() = None;
    *REPLACED.lock().unwrap() = None;
    // A handoff is for the one game played next.
    *HANDOFF.lock().unwrap() = NEXT_HANDOFF.lock().unwrap().take();
    if libs.is_empty() {
        return;
    }
    let ram = c.mem.bytes_mut();
    let api: &'static Api = Box::leak(Box::new(Api {
        ram: ram.as_mut_ptr(),
        ram_len: ram.len(),
        mod_ram_len: crate::MOD_RAM,
        cart: cart.as_mut_ptr(),
        cart_len: cart.len(),
        sha256: sha256.as_ptr(),
        sha256_len: sha256.len(),
        find_rom,
        set_override,
        call_original,
        regs,
        switch_game,
        handoff,
        set_override_with,
    }));
    for (name, lib) in libs {
        // SAFETY: the mod API's documented signature.
        let Ok(f) = (unsafe { lib.get::<extern "C" fn(&'static Api) -> bool>(INSTALL) }) else {
            eprintln!("warning: mod {name} has no install function");
            continue;
        };
        let before = hooked();
        if f(api) {
            println!("mod {name}: on");
            std::mem::forget(lib);
        } else {
            // Its library unloads below: hooks it set must not outlive it.
            drop_hooks_since(&before);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    extern "C" fn hook(_: *mut c_void) {}

    /// The tests share the hook table: one at a time.
    static ONE: Mutex<()> = Mutex::new(());

    #[test]
    fn a_declined_mod_leaves_no_hooks() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        set_override(0x8000_1000, hook);
        let before = hooked();
        set_override(0x8000_2000, hook);
        drop_hooks_since(&before);
        let h = hooked();
        assert!(h.contains_key(&0x8000_1000) && !h.contains_key(&0x8000_2000));
    }

    static SEEN: Mutex<Vec<char>> = Mutex::new(Vec::new());
    const CHAINED: u32 = 0x8000_4000;

    fn seen(m: char) {
        SEEN.lock().unwrap().push(m);
    }
    extern "C" fn a(c: *mut c_void) {
        seen('A');
        call_original(c, CHAINED);
    }
    extern "C" fn b(c: *mut c_void) {
        seen('B');
        call_original(c, CHAINED);
    }
    extern "C" fn b_alone(_: *mut c_void) {
        seen('B');
    }

    /// Runs the game's call of [`CHAINED`] (its own function marks `o`)
    /// with `hooks` set in load order; returns the marks.
    fn run_chain(hooks: &[ModHook]) -> Vec<char> {
        fn orig(_: &mut Ctx) {
            seen('o');
        }
        *HOOKS.lock().unwrap() = None;
        *REPLACED.lock().unwrap() = None;
        SEEN.lock().unwrap().clear();
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(16));
        c.set_override(CHAINED, orig);
        for h in hooks {
            add_hook(CHAINED, *h);
        }
        route(&mut c);
        c.call(CHAINED);
        std::mem::take(&mut *SEEN.lock().unwrap())
    }

    #[test]
    fn hooks_on_one_address_chain_in_load_order() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            run_chain(&[ModHook::Plain(a), ModHook::Plain(b)]),
            ['B', 'A', 'o']
        );
    }

    /// Whether `b_again` has called the hooked address again yet.
    static CALLED_AGAIN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    extern "C" fn b_again(c: *mut c_void) {
        seen('B');
        // Once, a guest call back into the hooked address from inside the hook.
        if !CALLED_AGAIN.swap(true, std::sync::atomic::Ordering::Relaxed) {
            ctx(c).call(CHAINED);
        }
        call_original(c, CHAINED);
    }

    #[test]
    fn a_call_back_into_a_hooked_address_runs_its_own_whole_chain() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        CALLED_AGAIN.store(false, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(
            run_chain(&[ModHook::Plain(a), ModHook::Plain(b_again)]),
            ['B', 'B', 'A', 'o', 'A', 'o'],
            "the inner call, then the rest of the outer chain"
        );
    }

    #[test]
    fn a_hook_that_skips_the_original_ends_the_chain() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(
            run_chain(&[ModHook::Plain(a), ModHook::Plain(b_alone)]),
            ['B']
        );
    }

    #[test]
    fn a_declined_mod_drops_only_its_own_hook() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *HOOKS.lock().unwrap() = None;
        set_override(CHAINED, a);
        let before = hooked();
        set_override(CHAINED, b);
        drop_hooks_since(&before);
        assert_eq!(hooked()[&CHAINED], 1);
    }

    /// A mod's state, handed to its hooks as data.
    static MARK: char = 'D';
    extern "C" fn with(c: *mut c_void, data: *mut c_void) {
        // SAFETY: set with `&MARK` below.
        seen(*unsafe { n64rusty_mod_api::state::<char>(data) });
        call_original(c, CHAINED);
    }
    fn mark() -> usize {
        &MARK as *const char as usize
    }

    #[test]
    fn a_data_hook_gets_its_data() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        assert_eq!(run_chain(&[ModHook::With(with, mark())]), ['D', 'o']);
    }

    #[test]
    fn plain_and_data_hooks_chain_in_load_order() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let hooks = [
            ModHook::Plain(a),
            ModHook::With(with, mark()),
            ModHook::Plain(b),
        ];
        assert_eq!(run_chain(&hooks), ['B', 'D', 'A', 'o']);
    }

    #[test]
    fn a_declined_mod_drops_its_data_hook() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *HOOKS.lock().unwrap() = None;
        set_override(CHAINED, a);
        let before = hooked();
        set_override_with(CHAINED, with, mark() as *mut c_void);
        drop_hooks_since(&before);
        assert_eq!(hooked()[&CHAINED], 1);
        assert!(matches!(chain(CHAINED)[..], [ModHook::Plain(_)]));
    }

    #[test]
    fn a_switch_to_an_unknown_rom_asks_for_nothing() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        *crate::ROM_PATH.lock().unwrap() = Some(std::env::temp_dir().join("none.z64"));
        *NEXT_HANDOFF.lock().unwrap() = None;
        let sha = "00".repeat(32);
        assert!(!switch_game(sha.as_ptr(), sha.len(), [1u8].as_ptr(), 1));
        assert!(NEXT_HANDOFF.lock().unwrap().is_none());
        assert!(n64rusty_host::one_window::take_request().is_none());
    }

    #[test]
    fn a_switch_hands_its_data_to_the_next_game_only() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let dir = std::env::temp_dir().join(format!("n64rusty-switch-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // The smallest cartridge a ROM reads as: big-endian magic, zeros.
        let mut cart = vec![0u8; 0x101000];
        cart[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        let other = dir.join("other.z64");
        std::fs::write(&other, &cart).unwrap();
        let sha = n64rusty_rom::Rom::from_bytes(cart).unwrap().sha256;
        *crate::ROM_PATH.lock().unwrap() = Some(dir.join("played.z64"));
        windowed_run();
        let data = b"DATA\x01";
        let ok = switch_game(sha.as_ptr(), sha.len(), data.as_ptr(), data.len());
        let asked = n64rusty_host::one_window::take_request();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(ok);
        assert_eq!(asked, Some(n64rusty_host::one_window::Next::Rom(other)));
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(16));
        let mut len = 0;
        install(Vec::new(), &mut c, &mut Vec::new(), "");
        let p = handoff(&mut len);
        // SAFETY: the handoff just returned.
        assert_eq!(unsafe { std::slice::from_raw_parts(p, len) }, data);
        install(Vec::new(), &mut c, &mut Vec::new(), "");
        assert!(handoff(&mut len).is_null());
    }

    /// Makes a run in a window, as the player's are, this test's run.
    fn windowed_run() {
        // The run keeps a pointer to its context: it must outlive the test.
        let c = Box::leak(Box::new(Ctx::new(n64rusty_runtime::Memory::new(16))));
        let settings = crate::os::Settings {
            window: true,
            ..crate::os::Settings::default()
        };
        crate::os::tests::enter_settings(settings, c);
    }

    /// A folder holding the smallest cartridge a ROM reads as, filled with
    /// `fill`, as `other.z64`; returns the folder and the ROM's SHA-256.
    fn other_rom(test: &str, fill: u8) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("n64rusty-{test}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut cart = vec![fill; 0x101000];
        cart[..4].copy_from_slice(&[0x80, 0x37, 0x12, 0x40]);
        std::fs::write(dir.join("other.z64"), &cart).unwrap();
        let sha = n64rusty_rom::Rom::from_bytes(cart).unwrap().sha256;
        (dir, sha)
    }

    #[test]
    fn a_switch_refuses_handoff_data_over_the_limit() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, sha) = other_rom("switch-limit", 0);
        *crate::ROM_PATH.lock().unwrap() = Some(dir.join("played.z64"));
        *NEXT_HANDOFF.lock().unwrap() = None;
        windowed_run();
        let over = vec![7u8; HANDOFF_MAX + 1];
        let refused = !switch_game(sha.as_ptr(), sha.len(), over.as_ptr(), over.len());
        let asked_over = n64rusty_host::one_window::take_request();
        let handed_over = NEXT_HANDOFF.lock().unwrap().take();
        let full = vec![7u8; HANDOFF_MAX];
        let taken = switch_game(sha.as_ptr(), sha.len(), full.as_ptr(), full.len());
        let asked_full = n64rusty_host::one_window::take_request();
        let handed_full = NEXT_HANDOFF.lock().unwrap().take();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(refused, "one byte over the limit");
        assert_eq!((asked_over, handed_over), (None, None));
        assert!(taken, "exactly the limit");
        assert!(asked_full.is_some());
        assert_eq!(handed_full, Some(full));
    }

    #[test]
    fn find_rom_reads_a_rom_once_and_hands_back_the_same_bytes() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (dir, sha) = other_rom("find-once", 1);
        *crate::ROM_PATH.lock().unwrap() = Some(dir.join("played.z64"));
        let (mut first_len, mut again_len) = (0, 0);
        let first = find_rom(sha.as_ptr(), sha.len(), &mut first_len);
        let again = find_rom(sha.as_ptr(), sha.len(), &mut again_len);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!first.is_null());
        assert_eq!(first, again, "the same bytes, not a new copy");
        assert_eq!((first_len, again_len), (0x101000, 0x101000));
        let missing = "00".repeat(32);
        assert!(find_rom(missing.as_ptr(), missing.len(), &mut again_len).is_null());
    }

    #[test]
    fn a_hook_on_a_replaced_routine_wraps_the_replacement() {
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        fn replacement(c: &mut Ctx) {
            c.r[2] = 7;
        }
        extern "C" fn wrap(c: *mut c_void) {
            call_original(c, 0x8000_3000);
            ctx(c).r[2] += 1;
        }
        let mut c = Ctx::new(n64rusty_runtime::Memory::new(16));
        c.set_override(0x8000_3000, replacement);
        set_override(0x8000_3000, wrap);
        route(&mut c);
        c.call(0x8000_3000);
        assert_eq!(c.r[2], 8);
    }
}
