//! The window's menu bar (Windows only): open a ROM, refresh rate, picture
//! shape, texture look, window size and full screen.

use winit::window::Window;

use crate::config::WindowConfig;

/// What a menu choice asks for.
#[derive(Clone, Debug, PartialEq)]
pub enum Action {
    /// Start the program again on another ROM file.
    OpenRom(std::path::PathBuf),
    /// Start the program again on one page of its start screen: `games`,
    /// `mods` or `settings`.
    Screen(&'static str),
    /// Draw this often; `Some(0.0)` is the display's rate.
    Refresh(Option<f64>),
    /// Widescreen on (true) or the console's 4:3 (false).
    Widescreen(bool),
    /// Textures as the console filters them (true) or crisp (false).
    ConsoleFilter(bool),
    /// Window size as a multiple of 320x240, leaving full screen.
    Scale(u32),
    /// Full screen on or off.
    Fullscreen,
    /// Turn the mod file on or off and start the program again.
    ToggleMod(std::path::PathBuf),
    /// Flip one `name = on|off` line of a mod's options file and start the
    /// program again.
    ToggleModOption(std::path::PathBuf, String),
    /// Open the `mods` folder in the file manager.
    OpenModsFolder,
}

/// The `mods` folder next to the program.
pub fn mods_dir() -> Option<std::path::PathBuf> {
    Some(crate::home()?.join("mods"))
}

/// Mod files in [`mods_dir`] with whether each is on (a name ending in
/// `.off` is off), sorted by name.
pub fn mods() -> Vec<(std::path::PathBuf, bool)> {
    let Some(Ok(dir)) = mods_dir().map(std::fs::read_dir) else {
        return Vec::new();
    };
    let lib = |n: &str| [".dll", ".so", ".dylib"].iter().any(|x| n.ends_with(x));
    let mut v: Vec<_> = dir
        .flatten()
        .map(|e| e.path())
        .filter_map(|p| {
            let n = p.file_name()?.to_string_lossy().into_owned();
            match n.strip_suffix(".off") {
                Some(base) if lib(base) => Some((p, false)),
                _ if lib(&n) => Some((p, true)),
                _ => None,
            }
        })
        .collect();
    v.sort();
    v
}

/// A mod's name: its file name without `.off` and the library extension.
pub fn mod_name(path: &std::path::Path) -> String {
    let n = path.file_name().unwrap_or_default().to_string_lossy();
    let base = n.trim_end_matches(".off");
    base.rsplit_once('.').map_or(base, |(a, _)| a).to_string()
}

/// A mod's options file: `<mod name>.txt` beside it, which the mod writes.
pub fn mod_options_file(path: &std::path::Path) -> std::path::PathBuf {
    path.with_file_name(format!("{}.txt", mod_name(path)))
}

/// The `name = on|off` lines of an options file; other lines are ignored.
pub fn mod_options(text: &str) -> Vec<(String, bool)> {
    text.lines()
        .filter_map(|l| {
            let (k, v) = l.split_once('=')?;
            match v.trim() {
                "on" => Some((k.trim().to_string(), true)),
                "off" => Some((k.trim().to_string(), false)),
                _ => None,
            }
        })
        .collect()
}

/// `text` with option `name` flipped between on and off.
pub fn flip_mod_option(text: &str, name: &str) -> String {
    text.lines()
        .map(|l| match l.split_once('=') {
            Some((k, v)) if k.trim() == name && ["on", "off"].contains(&v.trim()) => {
                let to = if v.trim() == "on" { "off" } else { "on" };
                format!("{} = {to}", k.trim())
            }
            _ => l.to_string(),
        })
        .map(|l| l + "\n")
        .collect()
}

/// Flips option `name` in the options file at `file`, keeping its other
/// lines. A missing file counts as empty; any other read error leaves the
/// file untouched and is returned, so a bad read never wipes the options.
pub fn toggle_mod_option(file: &std::path::Path, name: &str) -> std::io::Result<()> {
    let text = match std::fs::read_to_string(file) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e),
    };
    std::fs::write(file, flip_mod_option(&text, name))
}

/// The file name that turns the mod at `path` on or off.
pub fn toggled(path: &std::path::Path) -> std::path::PathBuf {
    let n = path.file_name().unwrap_or_default().to_string_lossy();
    match n.strip_suffix(".off") {
        Some(base) => path.with_file_name(base),
        None => path.with_file_name(format!("{n}.off")),
    }
}

/// Refresh choices: label and setting. Android also offers its default,
/// one picture per game frame; on PC that setting could not be saved (a
/// missing `refresh` loads as the PC default), so it is not offered there.
pub const REFRESH: &[(&str, Option<f64>)] = if cfg!(target_os = "android") {
    &[
        ("Match display", Some(0.0)),
        ("60 Hz", Some(60.0)),
        ("120 Hz", Some(120.0)),
        ("165 Hz", Some(165.0)),
        ("Game rate", None),
    ]
} else {
    &[
        ("Match display", Some(0.0)),
        ("60 Hz", Some(60.0)),
        ("120 Hz", Some(120.0)),
        ("165 Hz", Some(165.0)),
    ]
};

/// ROMs played before, newest first: `recent.txt` next to the program,
/// one path per line (the player keeps it). Only files still there.
pub fn recent_roms() -> Vec<std::path::PathBuf> {
    let Some(dir) = crate::home() else {
        return Vec::new();
    };
    // last-rom.txt: the one ROM older players remembered.
    let read = |f| std::fs::read_to_string(dir.join(f)).unwrap_or_default();
    merge_recent(&read("recent.txt"), &read("last-rom.txt"))
        .into_iter()
        .filter(|p| p.is_file())
        .collect()
}

/// The paths in `list`, in order, then those in `old` that `list` lacks.
fn merge_recent(list: &str, old: &str) -> Vec<std::path::PathBuf> {
    list.lines()
        .chain(old.lines().filter(|l| !list.lines().any(|r| r == *l)))
        .map(std::path::PathBuf::from)
        .collect()
}

/// Window size choices, as multiples of 320x240.
pub const SCALES: [u32; 3] = [2, 3, 4];

#[cfg(windows)]
pub use imp::Menu;

/// No menu bar on this system.
#[cfg(not(windows))]
pub struct Menu;

#[cfg(not(windows))]
impl Menu {
    /// Never a menu here.
    pub fn new(_: &Window, _: &WindowConfig, _: bool) -> Option<Menu> {
        None
    }
    /// Never a choice here.
    pub fn poll(&self) -> Option<Action> {
        None
    }
    /// Nothing to tick here.
    pub fn show(&self, _: &WindowConfig) {}
}

#[cfg(windows)]
mod imp {
    use super::*;
    use muda::{CheckMenuItem, ContextMenu, MenuEvent, MenuItem, PredefinedMenuItem, Submenu};
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};

    /// The window's menu bar and its items.
    pub struct Menu {
        _bar: muda::Menu,
        /// The window the bar is on, to unhook from it when dropped.
        hwnd: isize,
        open: MenuItem,
        list: MenuItem,
        mods_page: MenuItem,
        settings_page: MenuItem,
        games: Vec<(MenuItem, std::path::PathBuf)>,
        refresh: Vec<CheckMenuItem>,
        wide: CheckMenuItem,
        normal: CheckMenuItem,
        crisp: CheckMenuItem,
        console: CheckMenuItem,
        scales: Vec<MenuItem>,
        full: MenuItem,
        mods: Vec<(CheckMenuItem, std::path::PathBuf)>,
        /// Each mod's options: item, options file, option name.
        mod_options: Vec<(CheckMenuItem, std::path::PathBuf, String)>,
        mods_folder: MenuItem,
    }

    impl Drop for Menu {
        fn drop(&mut self) {
            // muda 0.17's own drop leaves its window hook in place, pointing
            // at the freed menu; the window lives on for the next game, and
            // its next repaint (as a game loads) then read freed memory.
            // SAFETY: the hook was set on this window by `new`; removing it
            // from a window that is already gone is a no-op.
            unsafe { self._bar.detach_menu_subclass_from_hwnd(self.hwnd) }
        }
    }

    fn check(label: &str) -> CheckMenuItem {
        CheckMenuItem::new(label, true, false, None)
    }

    /// `name` as a menu label: Windows reads '&' as a shortcut marker.
    fn menu_label(name: &str) -> String {
        name.replace('&', "&&")
    }

    /// Each option of each mod in `found`: item (greyed out while its mod is
    /// off), options file, option name.
    fn option_items(
        found: Vec<(std::path::PathBuf, bool)>,
    ) -> Vec<(CheckMenuItem, std::path::PathBuf, String)> {
        found
            .into_iter()
            .flat_map(|(p, on)| {
                let file = mod_options_file(&p);
                let text = std::fs::read_to_string(&file).unwrap_or_default();
                mod_options(&text).into_iter().map(move |(k, v)| {
                    let label = format!("    {}", menu_label(&k));
                    (CheckMenuItem::new(label, on, v, None), file.clone(), k)
                })
            })
            .collect()
    }

    impl Menu {
        /// Adds the menu bar to `window`, ticked as `cfg` says; with
        /// `start_screen` (a program with one, the player) the Game menu also
        /// offers "All games...", which starts the program again with no ROM.
        /// `None` when it is not a Win32 window or the bar cannot be made.
        pub fn new(window: &Window, cfg: &WindowConfig, start_screen: bool) -> Option<Menu> {
            let RawWindowHandle::Win32(h) = window.window_handle().ok()?.as_raw() else {
                return None;
            };
            let found = mods();
            let m = Menu {
                _bar: muda::Menu::new(),
                hwnd: h.hwnd.get(),
                open: MenuItem::new("Open ROM...", true, None),
                list: MenuItem::new("All games...", true, None),
                mods_page: MenuItem::new("Mods screen...", true, None),
                settings_page: MenuItem::new("Settings screen...", true, None),
                games: recent_roms()
                    .into_iter()
                    .map(|p| {
                        let name = menu_label(&p.file_stem().unwrap_or_default().to_string_lossy());
                        (MenuItem::new(name, true, None), p)
                    })
                    .collect(),
                refresh: REFRESH.iter().map(|(l, _)| check(l)).collect(),
                wide: check("Widescreen"),
                normal: check("Normal (4:3)"),
                crisp: check("Crisp textures"),
                console: check("Console textures"),
                scales: SCALES
                    .iter()
                    .map(|s| {
                        let (w, h) = (crate::launcher::W as u32, crate::launcher::H as u32);
                        MenuItem::new(format!("{}x{}", w * s, h * s), true, None)
                    })
                    .collect(),
                full: MenuItem::new("Full screen (F11)", true, None),
                mods: found
                    .iter()
                    .map(|(p, on)| {
                        let name = menu_label(&mod_name(p));
                        (CheckMenuItem::new(name, true, *on, None), p.clone())
                    })
                    .collect(),
                mod_options: option_items(found),
                mods_folder: MenuItem::new("Open mods folder", true, None),
            };
            let game = m.game_menu(start_screen)?;
            let refresh = m.refresh_menu()?;
            let view = m.view_menu(start_screen)?;
            let modm = m.mods_menu(start_screen)?;
            m._bar.append_items(&[&game, &refresh, &view, &modm]).ok()?;
            // SAFETY: the window outlives the menu, which the app drops first.
            unsafe {
                m._bar
                    .init_for_hwnd_with_theme(h.hwnd.get(), muda::MenuTheme::Dark)
            }
            .ok()?;
            m.show(cfg);
            Some(m)
        }

        /// The Game menu: "All games..." with `start_screen`, "Open ROM...",
        /// then the ROMs played before.
        fn game_menu(&self, start_screen: bool) -> Option<Submenu> {
            let separator = PredefinedMenuItem::separator();
            let mut items: Vec<&dyn muda::IsMenuItem> = vec![&self.open];
            if start_screen {
                items.insert(0, &self.list);
            }
            if !self.games.is_empty() {
                items.push(&separator);
            }
            items.extend(self.games.iter().map(|(i, _)| i as &dyn muda::IsMenuItem));
            Submenu::with_items("Game", true, &items).ok()
        }

        /// The Refresh menu: one choice per [`REFRESH`] rate.
        fn refresh_menu(&self) -> Option<Submenu> {
            let items: Vec<&dyn muda::IsMenuItem> = self
                .refresh
                .iter()
                .map(|i| i as &dyn muda::IsMenuItem)
                .collect();
            Submenu::with_items("Refresh", true, &items).ok()
        }

        /// The View menu: picture shape, textures, window sizes, full screen,
        /// and the settings screen with `start_screen`.
        fn view_menu(&self, start_screen: bool) -> Option<Submenu> {
            let after_shape = PredefinedMenuItem::separator();
            let after_textures = PredefinedMenuItem::separator();
            let before_screen = PredefinedMenuItem::separator();
            let mut items: Vec<&dyn muda::IsMenuItem> = vec![
                &self.wide,
                &self.normal,
                &after_shape,
                &self.crisp,
                &self.console,
                &after_textures,
            ];
            items.extend(self.scales.iter().map(|i| i as &dyn muda::IsMenuItem));
            items.push(&self.full);
            if start_screen {
                items.extend([&before_screen as &dyn muda::IsMenuItem, &self.settings_page]);
            }
            Submenu::with_items("View", true, &items).ok()
        }

        /// The Mods menu: each mod followed by its options, the mods folder,
        /// and the mods screen with `start_screen`.
        fn mods_menu(&self, start_screen: bool) -> Option<Submenu> {
            let separator = PredefinedMenuItem::separator();
            let mut items: Vec<&dyn muda::IsMenuItem> = Vec::new();
            for (i, p) in &self.mods {
                items.push(i);
                let file = mod_options_file(p);
                items.extend(
                    self.mod_options
                        .iter()
                        .filter(|(_, f, _)| *f == file)
                        .map(|(o, _, _)| o as &dyn muda::IsMenuItem),
                );
            }
            if !self.mods.is_empty() {
                items.push(&separator);
            }
            items.push(&self.mods_folder);
            if start_screen {
                items.push(&self.mods_page);
            }
            Submenu::with_items("Mods", true, &items).ok()
        }

        /// The next menu choice, if one was made.
        pub fn poll(&self) -> Option<Action> {
            let id = MenuEvent::receiver().try_recv().ok()?.id;
            for (item, page) in [
                (&self.list, "games"),
                (&self.mods_page, "mods"),
                (&self.settings_page, "settings"),
            ] {
                if id == *item.id() {
                    return Some(Action::Screen(page));
                }
            }
            if id == *self.open.id() {
                let rom = crate::launcher::open_rom()?;
                return Some(Action::OpenRom(rom));
            }
            if let Some((_, rom)) = self.games.iter().find(|(i, _)| *i.id() == id) {
                return Some(Action::OpenRom(rom.clone()));
            }
            if let Some((_, p)) = self.mods.iter().find(|(i, _)| *i.id() == id) {
                return Some(Action::ToggleMod(p.clone()));
            }
            if let Some((_, f, k)) = self.mod_options.iter().find(|(i, _, _)| *i.id() == id) {
                return Some(Action::ToggleModOption(f.clone(), k.clone()));
            }
            if let Some(k) = self.refresh.iter().position(|i| *i.id() == id) {
                return Some(Action::Refresh(REFRESH[k].1));
            }
            if let Some(k) = self.scales.iter().position(|i| *i.id() == id) {
                return Some(Action::Scale(SCALES[k]));
            }
            Some(match () {
                _ if id == *self.wide.id() => Action::Widescreen(true),
                _ if id == *self.normal.id() => Action::Widescreen(false),
                _ if id == *self.crisp.id() => Action::ConsoleFilter(false),
                _ if id == *self.console.id() => Action::ConsoleFilter(true),
                _ if id == *self.full.id() => Action::Fullscreen,
                _ if id == *self.mods_folder.id() => Action::OpenModsFolder,
                _ => return None,
            })
        }

        /// Ticks the choices `cfg` makes.
        pub fn show(&self, cfg: &WindowConfig) {
            for (item, (_, r)) in self.refresh.iter().zip(REFRESH) {
                item.set_checked(cfg.refresh == *r);
            }
            self.wide.set_checked(cfg.widescreen);
            self.normal.set_checked(!cfg.widescreen);
            self.crisp.set_checked(!cfg.console_filter);
            self.console.set_checked(cfg.console_filter);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        flip_mod_option, merge_recent, mod_options, mod_options_file, toggle_mod_option, toggled,
    };
    use std::path::{Path, PathBuf};

    #[test]
    fn recent_roms_keep_order_and_add_the_old_one_once() {
        let paths = |v: &[&str]| v.iter().map(PathBuf::from).collect::<Vec<_>>();
        assert_eq!(
            merge_recent("b.z64\na.z64\n", "a.z64\n"),
            paths(&["b.z64", "a.z64"])
        );
        assert_eq!(
            merge_recent("b.z64\n", "old.z64\n"),
            paths(&["b.z64", "old.z64"])
        );
        assert_eq!(merge_recent("", "old.z64"), paths(&["old.z64"]));
        assert_eq!(merge_recent("b.z64", ""), paths(&["b.z64"]));
        assert!(merge_recent("", "").is_empty());
    }

    #[test]
    fn toggling_an_option_keeps_other_lines() {
        let file = std::env::temp_dir().join(format!("opts-{}.txt", std::process::id()));
        std::fs::write(&file, "# comment\nbeam magic = on\nother = off\n").unwrap();
        toggle_mod_option(&file, "beam magic").unwrap();
        let back = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert_eq!(back, "# comment\nbeam magic = off\nother = off\n");
    }

    #[test]
    fn toggling_an_option_creates_a_missing_file() {
        let file = std::env::temp_dir().join(format!("opts-missing-{}.txt", std::process::id()));
        let _ = std::fs::remove_file(&file);
        toggle_mod_option(&file, "beam magic").unwrap();
        let created = file.is_file();
        std::fs::remove_file(&file).unwrap();
        assert!(created);
    }

    #[test]
    fn toggling_an_option_leaves_an_unreadable_file_alone() {
        let file = std::env::temp_dir().join(format!("opts-bad-utf8-{}.txt", std::process::id()));
        let bytes = b"beam magic = on\n\xff\n";
        std::fs::write(&file, bytes).unwrap();
        let result = toggle_mod_option(&file, "beam magic");
        let kept = std::fs::read(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(result.is_err());
        assert_eq!(kept, bytes);

        let dir = std::env::temp_dir().join(format!("opts-dir-{}.txt", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let result = toggle_mod_option(&dir, "beam magic");
        let still_dir = dir.is_dir();
        std::fs::remove_dir(&dir).unwrap();
        assert!(result.is_err());
        assert!(still_dir);
    }

    #[test]
    fn mod_options_read_and_flip() {
        let text = "# comment\nbeam magic = on\nother = off\n";
        assert_eq!(
            mod_options(text),
            vec![("beam magic".into(), true), ("other".into(), false)]
        );
        let flipped = flip_mod_option(text, "beam magic");
        assert_eq!(flipped, "# comment\nbeam magic = off\nother = off\n");
        assert_eq!(
            mod_options_file(Path::new("mods/strong-form.dll.off")),
            Path::new("mods/strong-form.txt")
        );
    }

    #[test]
    fn toggling_a_mod_adds_or_drops_off() {
        assert_eq!(
            toggled(Path::new("mods/a.dll")),
            Path::new("mods/a.dll.off")
        );
        assert_eq!(
            toggled(Path::new("mods/a.dll.off")),
            Path::new("mods/a.dll")
        );
    }
}
