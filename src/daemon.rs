//! The main poll loop: discovery/hotplug, dispatch, timers, back-off, reload.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use log::{debug, error, info, warn};

use crate::backoff;
use crate::config::PresetSwitch;
use crate::config::{Backoff, Config};
use crate::controller::{Slot, SlotError};
use crate::desktop::DesktopDevices;
use crate::hid;
use crate::osk::{self, Overlay, menu};
use crate::presets::{self, Presets};
use crate::status;
use crate::sys;

const RESCAN: Duration = Duration::from_secs(2);
const MAX_SLEEP: Duration = Duration::from_millis(1000);
/// A loop round busier than this holds back the controller's input: worth a warning.
const STALL: Duration = Duration::from_millis(30);

#[derive(Clone, Copy, Debug)]
enum Target {
    Hid,
    Pad,
    Clone,
    Osk,
    DevWatch,
    ProcScan,
}

pub struct Daemon {
    cfg: Config,
    cfg_path: PathBuf,
    slots: BTreeMap<String, Slot>,
    desk: DesktopDevices,
    last_scan: Option<Instant>,
    last_backoff: Option<Instant>,
    /// The /proc scan behind back-off and pass-through release, off the main loop.
    scanner: backoff::Scanner,
    osk: Overlay,
    presets: Presets,
    /// Focused window (app_id, title), from the overlay thread.
    focused: Option<(String, String)>,
    /// The focused app changed while no controller was driven by puckd: decide about its
    /// preset once one is.
    focus_pending: bool,
    /// New and removed hidraw nodes (None: inotify unavailable, scan every RESCAN).
    dev_watch: Option<sys::DevWatch>,
    /// Scan for devices on the next round (inotify event, failed open to retry).
    scan_due: Option<Instant>,
}

impl Daemon {
    pub fn new(cfg: Config, cfg_path: PathBuf) -> std::io::Result<Self> {
        let desk = DesktopDevices::create()?;
        let mut osk = Overlay::new()?;
        // Started right away: it also tracks the focused app for per-app presets.
        osk.keep_running();
        let presets = Presets::load(&presets::default_dir(), cfg.gamepad.clone());
        Ok(Self {
            cfg,
            cfg_path,
            slots: BTreeMap::new(),
            desk,
            last_scan: None,
            last_backoff: None,
            scanner: backoff::Scanner::new()?,
            osk,
            presets,
            focused: None,
            focus_pending: false,
            dev_watch: sys::DevWatch::new().map_err(|e| warn!("watching /dev failed ({e}), polling instead")).ok(),
            scan_due: None,
        })
    }

    /// Look for added and removed controller nodes. Returns false if a node could not be
    /// opened (yet: udev may still be setting its permissions), to try again later.
    fn rescan(&mut self) -> bool {
        let mut ok = true;
        let found = hid::scan();
        // Removed nodes.
        let gone: Vec<String> = self.slots.keys().filter(|k| !found.iter().any(|f| &f.node == *k)).cloned().collect();
        for k in gone {
            self.drop_slot(&k, "device removed");
        }
        for info in found {
            if self.slots.contains_key(&info.node) {
                continue;
            }
            match Slot::open(info.clone(), &self.cfg) {
                Ok(s) => {
                    info!("found {} [{:04x}:{:04x} {}]", s.label(), info.vid, info.pid, info.uniq);
                    self.slots.insert(info.node.clone(), s);
                }
                Err(e) => {
                    // Typically a permission problem; retry later.
                    ok = false;
                    debug!("cannot open {}: {e}", info.dev.display());
                    if e.kind() == std::io::ErrorKind::PermissionDenied {
                        warn!("{}: permission denied (install the udev rule, see README)", info.dev.display());
                    }
                }
            }
        }
        ok
    }

    /// A controller puckd drives (connected, not taken over by Steam).
    fn any_active(&self) -> bool {
        self.slots.values().any(|s| s.is_active())
    }

    fn drop_slot(&mut self, node: &str, why: &str) {
        if let Some(mut s) = self.slots.remove(node) {
            info!("{}: {why}", s.label());
            s.close(&self.cfg, &mut self.desk);
            status::remove(&s.info);
            if let Some(t) = s.toast.take() {
                self.osk.toast(t);
            }
        }
    }

    /// The nodes the next /proc scan looks at: the controllers (for back-off) and the
    /// clones in use (to notice their client letting go).
    fn scan_devs(&self) -> Vec<PathBuf> {
        let mut devs: Vec<PathBuf> = Vec::new();
        if self.cfg.general.backoff != Backoff::Never {
            devs.extend(self.slots.values().map(|s| s.info.dev.clone()));
        }
        devs.extend(self.slots.values().filter_map(|s| s.clone_in_use()));
        devs
    }

    fn check_backoff(&mut self, scan: &backoff::Scan) {
        for s in self.slots.values_mut() {
            s.check_passthrough(scan, &self.cfg, &mut self.desk);
        }
        let mode = self.cfg.general.backoff;
        if mode == Backoff::Never {
            for s in self.slots.values_mut() {
                s.reclaim();
            }
            return;
        }
        for s in self.slots.values_mut() {
            // A slot found after the scan started: wait for the next one.
            let Some(list) = scan.get(&s.info.dev) else { continue };
            let others: Vec<_> = list.iter().filter(|o| mode == Backoff::Any || o.is_steam()).cloned().collect();
            if let Some(o) = others.first() {
                s.back_off(&format!("{} (pid {})", o.comm, o.pid), &mut self.desk);
            } else {
                s.reclaim();
            }
        }
    }

    fn handle_osk_events(&mut self) {
        let owner = self.osk.owner().map(str::to_string);
        let mut keys = false;
        for e in self.osk.drain() {
            match e {
                osk::Event::Key { code, down } => {
                    self.desk.key(code, down);
                    keys = true;
                }
                osk::Event::Haptic { click, side } => {
                    if let Some(s) = owner.as_ref().and_then(|o| self.slots.get_mut(o)) {
                        s.overlay_haptic(click, side, &self.cfg);
                    }
                }
                osk::Event::Focus { app, title } => self.on_focus(app, title),
                osk::Event::Set { id, value } => match menu::apply(&mut self.cfg, &id, &value) {
                    menu::Effect::Config => {
                        debug!("overlay: {id} = {}", value.display());
                        self.config_changed();
                    }
                    menu::Effect::PresetNew(name) => {
                        let name = if name.trim().is_empty() { self.presets.unique_name("Preset") } else { name };
                        match self.presets.save(&name, &self.cfg.gamepad) {
                            Ok(n) => info!("saved preset \"{n}\""),
                            Err(e) => error!("saving preset failed: {e}"),
                        }
                    }
                    menu::Effect::PresetSave => {
                        if let Some(n) = self.presets.active.clone()
                            && let Err(e) = self.presets.save(&n, &self.cfg.gamepad)
                        {
                            error!("saving preset failed: {e}");
                        }
                    }
                    menu::Effect::PresetSaveDefault => {
                        let mut gp = self.cfg.gamepad.clone();
                        gp.remap = self.presets.default.remap.clone();
                        match menu::save_default_preset(&gp, &self.cfg_path) {
                            Ok(()) => self.presets.default = gp,
                            Err(e) => error!("saving the Default preset failed: {e}"),
                        }
                    }
                    menu::Effect::PresetDiscard => {
                        self.cfg.gamepad = self.presets.saved().clone();
                        self.config_changed();
                    }
                    menu::Effect::PresetRename(new) => {
                        if let Some(old) = self.presets.active.clone()
                            && let Err(e) = self.presets.rename(&old, &new)
                        {
                            error!("renaming preset failed: {e}");
                        }
                    }
                    menu::Effect::PresetLoad(n) => self.load_preset(n.as_deref(), true),
                    menu::Effect::PresetDelete => {
                        if let Some(n) = self.presets.active.clone() {
                            match self.presets.delete(&n) {
                                Ok(()) => info!("deleted preset \"{n}\" (keeping its settings as unsaved changes)"),
                                Err(e) => error!("deleting preset failed: {e}"),
                            }
                        }
                    }
                    menu::Effect::PowerOff => {
                        self.osk.close();
                        if let Some(s) = owner.as_ref().and_then(|o| self.slots.get_mut(o))
                            && let Err(e) = s.power_off()
                        {
                            error!("turning the controller off failed: {e}");
                        }
                    }
                    menu::Effect::ControllerName(name) => {
                        let serial =
                            owner.as_ref().and_then(|o| self.slots.get(o)).and_then(|s| s.serial()).map(str::to_string);
                        if let Some(serial) = serial {
                            let name = name.trim().to_string();
                            if name.is_empty() {
                                self.cfg.names.remove(&serial);
                            } else {
                                self.cfg.names.insert(serial.clone(), name.clone());
                            }
                            info!("controller {serial} is now called \"{name}\"");
                            if let Err(e) = menu::save_names(&self.cfg, &self.cfg_path) {
                                error!("saving the controller name failed: {e}");
                            }
                            for s in self.slots.values_mut() {
                                s.update_name(&self.cfg);
                            }
                        }
                    }
                    menu::Effect::PresetApp(app, on) => {
                        if let Some(n) = self.presets.active.clone()
                            && let Err(e) = self.presets.set_app(&app, &n, on)
                        {
                            error!("saving app presets failed: {e}");
                        }
                    }
                    menu::Effect::Mode(m) => {
                        if let Some(s) = owner.as_ref().and_then(|o| self.slots.get_mut(o)) {
                            s.set_mode(m, &self.cfg, &mut self.desk);
                        }
                    }
                    menu::Effect::Save => match menu::save(&self.cfg, &self.cfg_path) {
                        Ok(()) => info!("saved settings to {}", self.cfg_path.display()),
                        Err(e) => error!("saving settings failed: {e}"),
                    },
                    menu::Effect::OskPosition => {
                        debug!("overlay: moved to {}", self.cfg.general.osk_position.name());
                        if let Err(e) = menu::save_osk_position(&self.cfg, &self.cfg_path) {
                            error!("saving the overlay position failed: {e}");
                        }
                    }
                    menu::Effect::None => {}
                },
                osk::Event::Closed => info!("overlay closed by the compositor"),
                osk::Event::Failed(e) => warn!("on-screen keyboard unavailable: {e}"),
            }
        }
        if keys {
            self.desk.sync();
        }
    }

    /// Banner after a mode switch, naming the hold-to-switch button.
    fn mode_banners(&mut self) {
        let several = self.slots.values().filter(|s| s.is_active()).count() > 1;
        let glyph = menu::button_glyph(&self.cfg.general.switch_button);
        for s in self.slots.values_mut() {
            // The open overlay already shows the mode in its header.
            if !std::mem::take(&mut s.mode_switched) || self.osk.owner().is_some() {
                continue;
            }
            let (title, next) = match s.mode {
                crate::config::Mode::Gamepad => ("Gamepad mode", "desktop mode"),
                crate::config::Mode::Desktop => ("Desktop mode", "gamepad mode"),
            };
            let named = !s.display_name().starts_with("Controller ");
            let who = if several || named { s.display_name() } else { String::new() };
            self.osk.toast(osk::Toast {
                title: title.into(),
                line: osk::ToastLine::Hold { who, glyph: glyph.clone(), next: next.into() },
                secs: osk::Toast::SHORT,
            });
        }
    }

    /// Re-apply the config to every slot after a change.
    fn config_changed(&mut self) {
        for s in self.slots.values_mut() {
            s.apply_config(&self.cfg, &mut self.desk);
        }
    }

    /// Load a preset (None = Default) into the gamepad part of the config.
    fn load_preset(&mut self, name: Option<&str>, manual: bool) {
        let Some(gp) = self.presets.activate(name, manual) else {
            warn!("no preset \"{}\"", name.unwrap_or(presets::DEFAULT_NAME));
            return;
        };
        info!("preset \"{}\"{}", self.presets.active_name(), if manual { "" } else { " (for the focused app)" });
        self.cfg.gamepad = gp;
        self.config_changed();
    }

    /// Another window got focus: offer (or apply) its preset, or go back from an app's preset.
    fn on_focus(&mut self, app: String, title: String) {
        debug!("focused app: {app} ({title})");
        // Same app, new window title: only the shown name changes.
        let same = self.focused.as_ref().is_some_and(|(a, _)| *a == app);
        self.focused = Some((app.clone(), title));
        if same {
            return;
        }
        // No controller to use a preset with (or to answer a popup): decide when one is.
        if !self.any_active() {
            self.focus_pending = true;
            return;
        }
        self.apply_focus();
    }

    /// Offer, apply or leave the focused app's preset.
    fn apply_focus(&mut self) {
        self.focus_pending = false;
        let Some(app) = self.focused.as_ref().map(|(a, _)| a.clone()) else { return };
        let mode = self.cfg.general.preset_switch;
        let Some(p) = self.presets.for_app(&app).map(str::to_string) else {
            self.osk.dismiss();
            // Leaving an app whose preset was switched to: back to the hand-picked one,
            // unless there are unsaved changes.
            if self.presets.auto_app.take().is_some() && mode != PresetSwitch::Off {
                if self.presets.state(&self.cfg.gamepad) == presets::State::Clean {
                    let back = self.presets.manual.clone();
                    self.load_preset(back.as_deref(), true);
                } else {
                    info!("keeping the modified preset (unsaved changes)");
                }
            }
            return;
        };
        if self.presets.active.as_deref() == Some(p.as_str()) {
            return;
        }
        let decided = self.presets.decided.get(&app).copied();
        match (mode, decided) {
            (PresetSwitch::Off, _) | (_, Some(false)) => {}
            (PresetSwitch::Auto, _) | (_, Some(true)) => self.switch_for_app(&p, &app),
            (PresetSwitch::Ask, None) => {
                let shown = self.focused.as_ref().map(|(a, t)| presets::app_display(a, t)).unwrap_or_default();
                self.osk.ask(&p, &app, &shown)
            }
        }
    }

    fn switch_for_app(&mut self, preset: &str, app: &str) {
        if self.presets.auto_app.is_none() {
            // Remember what to return to (the current preset, if it was chosen by hand).
            self.presets.manual = self.presets.active.clone();
        }
        self.load_preset(Some(preset), false);
        self.presets.auto_app = Some(app.to_string());
    }

    /// Keep the overlay's header and pages in sync with its owner slot.
    fn sync_osk_status(&mut self) {
        let Some(owner) = self.osk.owner().map(str::to_string) else { return };
        let Some(slot) = self.slots.get(&owner) else {
            self.osk.close();
            return;
        };
        let st = menu::status(&menu::StatusCtx {
            cfg: &self.cfg,
            presets: &self.presets,
            app: self.focused.as_ref().map(|(a, t)| (a.as_str(), t.as_str())),
            slot: &slot.info.slot_label(),
            serial: slot.serial(),
            name: &slot.display_name(),
            mode: slot.mode,
            battery: slot.battery(),
            native: slot.native_client(),
        });
        self.osk.status(&owner, st);
    }

    fn reload(&mut self) {
        match Config::load(&self.cfg_path) {
            Ok(cfg) => {
                info!("reloaded {}", self.cfg_path.display());
                self.presets.default = cfg.gamepad.clone();
                let gp = self.presets.saved().clone();
                self.cfg = cfg;
                self.cfg.gamepad = gp;
                self.config_changed();
            }
            Err(e) => error!("config reload failed, keeping the old config: {e}"),
        }
    }

    pub fn run(&mut self) {
        info!(
            "puckd {} running ({:?} profile, starting in {:?} mode)",
            env!("CARGO_PKG_VERSION"),
            self.cfg.gamepad.profile,
            self.cfg.general.start_mode
        );
        let backoff_every = Duration::from_millis(self.cfg.general.backoff_check_ms.max(250));
        while !sys::quit_requested() {
            let round = Instant::now();
            if sys::take_reload() {
                self.reload();
            }
            let now = Instant::now();
            // Device scan: at start, on inotify events, to retry a failed open, or every
            // RESCAN without inotify.
            let scan = self.last_scan.is_none()
                || self.scan_due.is_some_and(|t| now >= t)
                || (self.dev_watch.is_none() && self.last_scan.is_some_and(|t| now.duration_since(t) >= RESCAN));
            if scan {
                self.scan_due = None;
                if !self.rescan() {
                    self.scan_due = Some(now + RESCAN);
                }
                self.last_scan = Some(now);
            }
            // Who else has the controller (/proc scan): only while there is a controller.
            let busy = self.slots.values().any(|s| s.busy());
            if !busy {
                self.last_backoff = None;
            } else if !self.scanner.pending()
                && self.last_backoff.is_none_or(|t| now.duration_since(t) >= backoff_every)
            {
                let devs = self.scan_devs();
                self.scanner.request(devs);
                self.last_backoff = Some(now);
            }

            let mut fds = vec![self.osk.wake_fd(), self.scanner.fd()];
            let mut targets: Vec<(String, Target)> =
                vec![(String::new(), Target::Osk), (String::new(), Target::ProcScan)];
            if let Some(w) = &self.dev_watch {
                fds.push(w.fd());
                targets.push((String::new(), Target::DevWatch));
            }
            for (k, s) in &self.slots {
                if let Some(fd) = s.hid_fd() {
                    fds.push(fd);
                    targets.push((k.clone(), Target::Hid));
                }
                if let Some(fd) = s.pad_fd() {
                    fds.push(fd);
                    targets.push((k.clone(), Target::Pad));
                }
                if let Some(fd) = s.clone_fd() {
                    fds.push(fd);
                    targets.push((k.clone(), Target::Clone));
                }
            }
            // Nothing connected: sleep until a device, the overlay or a signal wakes us.
            let mut wake: Option<Instant> = busy.then_some(now + MAX_SLEEP);
            let poll_scan = self.dev_watch.is_none().then(|| self.last_scan.map(|t| t + RESCAN)).flatten();
            let backoff_at = self.last_backoff.filter(|_| !self.scanner.pending()).map(|t| t + backoff_every);
            let slot_deadlines: Vec<Instant> =
                self.slots.values().filter_map(|s| s.next_deadline(now, &self.cfg)).collect();
            for t in [self.osk.prompt_deadline(), self.scan_due, poll_scan, backoff_at]
                .into_iter()
                .flatten()
                .chain(slot_deadlines)
            {
                wake = Some(wake.map_or(t, |w| w.min(t)));
            }
            let timeout = wake.map(|w| w.saturating_duration_since(Instant::now()));
            let before_poll = round.elapsed();
            let revents = match sys::poll(&fds, timeout) {
                Ok(r) => r,
                Err(e) => {
                    error!("poll: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                    continue;
                }
            };

            let now = Instant::now();
            let mut dead = Vec::new();
            // Where a busy round's time went, for the stall warning.
            let mut phases: Vec<(String, Duration)> = vec![("before poll".into(), before_poll)];
            let mut t = Instant::now();
            let mut lap = |name: &dyn Fn() -> String| {
                let d = t.elapsed();
                if d >= Duration::from_millis(5) {
                    phases.push((name(), d));
                }
                t = Instant::now();
            };
            for ((key, target), rev) in targets.iter().zip(revents) {
                if rev == 0 {
                    continue;
                }
                lap(&|| "between handlers".into());
                if let Target::Osk = target {
                    self.handle_osk_events();
                    lap(&|| "overlay events".into());
                    continue;
                }
                if let Target::ProcScan = target {
                    if let Some(scan) = self.scanner.take() {
                        self.check_backoff(&scan);
                    }
                    lap(&|| "scan result".into());
                    continue;
                }
                if let Target::DevWatch = target {
                    if self.dev_watch.as_ref().is_some_and(|w| w.hidraw_changed()) {
                        self.scan_due = Some(now);
                    }
                    lap(&|| "dev watch".into());
                    continue;
                }
                let Some(slot) = self.slots.get_mut(key) else { continue };
                match target {
                    Target::Osk | Target::DevWatch | Target::ProcScan => {}
                    Target::Hid => {
                        if rev & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL) != 0 && rev & libc::POLLIN == 0 {
                            dead.push(key.clone());
                            continue;
                        }
                        if let Err(SlotError::Gone(e)) =
                            slot.on_hid_readable(now, &self.cfg, &mut self.desk, &mut self.osk)
                        {
                            debug!("{}: read error: {e}", slot.label());
                            dead.push(key.clone());
                        }
                    }
                    Target::Pad => slot.on_pad_readable(now),
                    Target::Clone => slot.on_clone_readable(&self.cfg, &mut self.desk),
                }
                lap(&|| format!("{key} {target:?}"));
            }
            for k in dead {
                self.drop_slot(&k, "device gone");
            }
            lap(&|| "dropping slots".into());
            for (k, s) in self.slots.iter_mut() {
                s.tick(now, &self.cfg, &mut self.desk, &mut self.osk);
                lap(&|| format!("{k} timers"));
            }
            // Owner gone, disconnected, backed off or taken over by Steam: close the overlay
            // (and whatever it was asking, e.g. a name being typed).
            if let Some(o) = self.osk.owner()
                && self.slots.get(o).is_none_or(|s| !s.is_active())
            {
                self.osk.close();
            }
            // A question no controller can answer any more (all taken over by Steam): drop it,
            // nothing is done. Banners time out by themselves.
            if self.osk.prompt_active()
                && self.slots.values().any(|s| s.steam_has_it())
                && !self.slots.values().any(|s| s.is_active())
            {
                info!("no controller left to answer the popup, dismissing it");
                self.osk.dismiss();
            }
            lap(&|| "overlay close/dismiss".into());
            self.mode_banners();
            for s in self.slots.values_mut() {
                if let Some(t) = s.toast.take() {
                    self.osk.toast(t);
                }
            }
            lap(&|| "banners".into());
            self.osk.tick();
            lap(&|| "overlay tick".into());
            for (p, app, answer) in self.osk.take_answers() {
                match answer {
                    osk::Answer::Session => {
                        self.presets.decided.insert(app.clone(), true);
                    }
                    osk::Answer::No => {
                        self.presets.decided.insert(app.clone(), false);
                    }
                    osk::Answer::Once => {}
                }
                let still_focused = self.focused.as_ref().is_some_and(|(a, _)| *a == app);
                if answer != osk::Answer::No && still_focused {
                    self.switch_for_app(&p, &app);
                }
            }
            if self.focus_pending && self.any_active() {
                self.apply_focus();
            }
            lap(&|| "answers/focus".into());
            self.osk.keep_running();
            lap(&|| "overlay keep running".into());
            self.sync_osk_status();
            lap(&|| "overlay status".into());
            let busy_for = before_poll + now.elapsed();
            if busy_for >= STALL {
                let what: Vec<String> = phases
                    .iter()
                    .filter(|(_, d)| *d >= Duration::from_millis(5))
                    .map(|(n, d)| format!("{n} {} ms", d.as_millis()))
                    .collect();
                warn!("main loop busy for {} ms (input waits meanwhile): {}", busy_for.as_millis(), what.join(", "));
            }
        }
        info!("shutting down");
        for s in self.slots.values_mut() {
            s.restore_lizard();
            status::remove(&s.info);
        }
    }
}
