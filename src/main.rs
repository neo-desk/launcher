//! Launcher: type a few letters to find and open an app.
//!
//!     cargo run -p neo-launcher            # opens the search window
//!     cargo run -p neo-launcher -- --hidden
//!     cargo run -p neo-launcher -- --snapshot target/snapshots
//!
//! Command+' on macOS and Ctrl+' on Windows bring it up from anywhere while
//! it runs in the background; the installed app starts at login for that.
//! Enter opens the top match, Up and Down choose another, and Escape, or a
//! click elsewhere, puts it away. The search is fuzzy and always has an
//! answer: letters match in order with gaps allowed, and when nothing
//! matches the closest names are shown. Apps opened often rank higher.
//!
//! On Linux no shortcut is taken yet: bind `neo-launcher` to a key in the
//! window manager, and it opens, launches and exits.

// Release builds on Windows open no console window.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod apps;
mod fuzzy;
mod habit;
mod watch;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;
use std::rc::Rc;

use global_hotkey::hotkey::{Code, HotKey, Modifiers as HotMods};
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use neo::frp::{self, Behavior, Mut, Sink};
use neo::prelude::*;
use neo::{Image, Inputs, Key, Outputs, Point, Proxy, Reactive, Rect, Size, WindowState};
use neo_desktop::control::{Commands, Effect, Reply};
use neo_desktop::live::{Known, Live};
use neo_desktop::reactive::Shared;
use neo_desktop::Desktop;
use serde_json::json;

use apps::AppEntry;
use habit::Habits;

/// How many matches are listed.
const ROWS: usize = 8;
const ROW_H: f32 = 46.0;
const WIDTH: f32 = 640.0;
/// The search field, the rows and the hint under them.
const HEIGHT: f32 = 66.0 + ROWS as f32 * ROW_H + 44.0;
const SHORTCUT: &str = if cfg!(target_os = "macos") { "⌘'" } else { "Ctrl+'" };
/// The bar for asking Apollo is the search field and a line under it.
const ASK_HEIGHT: f32 = 66.0 + 44.0;
const ASK_SHORTCUT: &str = if cfg!(target_os = "macos") { "⌘⇧A" } else { "Ctrl+Shift+A" };

#[derive(Clone, Debug)]
enum Msg {
    Query(String),
    Move(isize),
    Launch,
    LaunchAt(usize),
    Toggle,
    /// Show the bar for asking Apollo, or put it away.
    ToggleAsk,
    Hide,
    /// Icons read: each app's, with the stamp of the copy it was read from.
    Icons(Vec<(PathBuf, Option<SystemTime>, Image)>),
    /// An app was added to one of the folders, taken out or put back.
    AppsChanged,
    /// Start again on the version installed, as NeoToolbox's Restart
    /// button asks.
    Restart,
    /// `launcher.matches`, answered with the matches listed.
    Matches(Reply),
}

/// What the Launcher can be asked to do by name: from a key in its
/// settings file, a hook, or `neo run launcher.…`.
fn commands() -> Commands<Msg> {
    Commands::new("neo-launcher", "launcher")
        .add("toggle", "Shows the list of apps, or puts it away if it is showing.", || Msg::Toggle)
        .effect(Effect::Change)
        .add("ask", "Shows the bar for asking Apollo, or puts it away if it is showing.", || Msg::ToggleAsk)
        .effect(Effect::Change)
        .add("hide", "Puts the window away.", || Msg::Hide)
        .effect(Effect::Change)
        .with("search", "text: text", "Puts TEXT in the search field, in place of what is there.", |a| Ok(Msg::Query(a.text(0)?)))
        .effect(Effect::Change)
        .query("matches", "", "list {name: text, path: path, place: text}", "The matches listed now for what is typed, the best first: the Nth is the one `launcher.open-match N` opens.", |_, reply| Ok(Msg::Matches(reply)))
        .effect(Effect::Read)
        .add("next", "Chooses the next match.", || Msg::Move(1))
        .effect(Effect::Change)
        .add("previous", "Chooses the match before.", || Msg::Move(-1))
        .effect(Effect::Change)
        .with("move", "n: integer", "Moves the choice N matches down, or up if N is less than nothing.", |a| Ok(Msg::Move(a.number(0)? as isize)))
        .effect(Effect::Change)
        .add("open", "Opens the chosen match, or asks Apollo what was typed in the bar for asking it.", || Msg::Launch)
        .effect(Effect::Change)
        .with("open-match", "n: integer", "Opens the Nth match in the list (1 is the first).", |a| Ok(Msg::LaunchAt((a.number(0)? as usize).saturating_sub(1))))
        .effect(Effect::Change)
        .restart(|| Msg::Restart)
        .event("shown", "asking: bool", "The window was shown: as the list of apps, or as the bar for asking Apollo if asking is true.")
        .event("hidden", "", "The window was put away.")
        .event("launched", "app: text, path: path", "An app was opened from the list: its name, and where it is.")
        .event("asked", "question: text", "A question was handed to Apollo from the bar.")
}

fn history_path() -> PathBuf {
    neo_desktop::config_dir().join("launcher-history")
}

fn load_habits() -> Habits {
    Habits::decode(&std::fs::read_to_string(history_path()).unwrap_or_default(), habit::now())
}

fn save_habits(habits: &Habits) {
    let path = history_path();
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(path, habits.encode(habit::now()));
}

/// Ranks every app against `query` and keeps the best: the indices into
/// `apps`, best first.
fn search(apps: &[AppEntry], query: &str, habits: &Habits) -> Vec<usize> {
    let now = habit::now();
    let mut ranked: Vec<(i64, usize)> = apps
        .iter()
        .enumerate()
        .map(|(i, app)| {
            // Apps opened often and lately get a nudge, never enough to beat a much better match.
            (fuzzy::score(query, &app.name).0 as i64 + habits.nudge(&app.path, now), i)
        })
        .collect();
    // With nothing typed every name fits alike: what is opened most and
    // most lately comes first, and the rest by name.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| apps[a.1].name.to_lowercase().cmp(&apps[b.1].name.to_lowercase())));
    ranked.into_iter().take(ROWS).map(|(_, i)| i).collect()
}

/// Whether the window is up, and as what: a fold over what shows it and
/// puts it away.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct Window {
    shown: bool,
    /// Whether the window has had keyboard focus since it was last shown.
    /// Losing focus only means "the user went elsewhere" after that.
    focused: bool,
    /// Counts each time the window is shown, to give the search field
    /// focus afresh.
    showings: u64,
    /// The window is the bar for asking Apollo, and not the list of apps.
    asking: bool,
}

/// What shows the window or puts it away.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Turn {
    Toggle,
    Ask,
    Hide,
    Focus(bool),
}

impl Window {
    fn show(self, asking: bool) -> Window {
        Window { shown: true, focused: false, showings: self.showings + 1, asking }
    }

    fn hide(self) -> Window {
        Window { shown: false, focused: false, ..self }
    }

    /// The window after `turn`, and whether it was put away.
    fn turned(self, turn: Turn) -> (Window, bool) {
        match turn {
            // The same key puts it away; from the list of apps, it turns the window into the bar.
            Turn::Ask if self.shown && self.asking => (self.hide(), true),
            Turn::Ask => (self.show(true), false),
            Turn::Toggle if self.shown && !self.asking => (self.hide(), true),
            Turn::Toggle => (self.show(false), false),
            Turn::Hide => (self.hide(), true),
            Turn::Focus(true) => (Window { focused: true, ..self }, false),
            // A click on another app puts the launcher away. A window that
            // never had focus, as when it first opens behind another app,
            // is told "not focused" too and must stay.
            Turn::Focus(false) if self.shown && self.focused => (self.hide(), true),
            Turn::Focus(false) => (Window { focused: false, ..self }, false),
        }
    }

    /// Where the window is and how big: centred, a little above the
    /// middle of `screen`, where the eye goes first.
    fn state(&self, screen: Rect) -> WindowState {
        let position = (screen != Rect::ZERO).then(|| Point::new((screen.x + (screen.w - WIDTH) * 0.5).round(), (screen.y + screen.h * 0.22).round()));
        WindowState { visible: self.shown, always_on_top: true, bare: true, size: Some(Size::new(WIDTH, if self.asking { ASK_HEIGHT } else { HEIGHT })), position, hidden_from_capture: false, passive: false }
    }
}

/// The Launcher, as it starts.
struct Launcher {
    desktop: Desktop,
    apps: Vec<AppEntry>,
    /// Which apps are opened, how often and how lately.
    habits: Habits,
    query: String,
    shown: bool,
    asking: bool,
    /// With no shortcut to bring it back, putting the window away quits.
    register_hotkey: bool,
}

impl Launcher {
    fn new(register_hotkey: bool, apps: Vec<AppEntry>, habits: Habits) -> Self {
        Self { desktop: Desktop::load(), apps, habits, query: String::new(), shown: true, asking: false, register_hotkey }
    }
}

/// What a running Launcher holds, for tests to look at.
#[cfg_attr(not(test), allow(dead_code))]
struct Running {
    window: Behavior<Window>,
    query: Behavior<String>,
    apps: Behavior<Rc<Vec<AppEntry>>>,
    results: Behavior<Rc<Vec<usize>>>,
    selected: Behavior<usize>,
    error: Behavior<Option<String>>,
    shared: Shared<Msg>,
}

/// What came of opening an app or asking Apollo, which happens just after
/// the moment it is asked for.
#[derive(Clone, Debug)]
enum Outcome {
    Launched(AppEntry),
    Asked(String),
    Failed(String),
}

impl Reactive for Launcher {
    type Message = Msg;
    type Handle = Running;

    fn build(self, io: Inputs<Msg>) -> (Outputs<Msg>, Running) {
        let shared = Shared::with(&io, self.desktop, commands(), frp::Event::never());
        let ui = &io.ui;
        let register_hotkey = self.register_hotkey;

        // The shortcuts, registered when the app starts, and kept alive as
        // long as it runs. Linux window managers bind the key themselves, for now.
        let hotkeys = Mut::new(None::<GlobalHotKeyManager>);
        if register_hotkey && !cfg!(all(unix, not(target_os = "macos"))) {
            hotkeys.on(&io.started, |h, proxy| {
                *h = register_hotkeys(proxy);
                true
            });
        }
        let has_hotkeys = hotkeys.map(|h| h.is_some());

        // Whether it starts at login, kept in step with its settings file:
        // now, and whenever the setting comes to differ.
        if register_hotkey {
            let live = Live::new("neo-launcher", &shared.poll);
            let wanted = live.file(&Behavior::constant(Known::new())).map(|f| f.flag(&["launch-at-startup"]) != Some(false));
            keep_at_startup(wanted.sample());
            let last = Cell::new(wanted.sample());
            shared
                .poll
                .delay()
                .snapshot(&wanted, |(), w| w)
                .listen(move |w| {
                    if last.replace(w) != w {
                        keep_at_startup(w);
                    }
                })
                .forever();
        }

        let outcomes_sink = Sink::<Outcome>::new();
        let outcomes = outcomes_sink.event();

        // The window: a fold over what shows it and puts it away, opening an
        // app or asking Apollo among them.
        let turns = only(ui, |m| match m {
            Msg::Toggle => Some(Turn::Toggle),
            Msg::ToggleAsk => Some(Turn::Ask),
            Msg::Hide => Some(Turn::Hide),
            _ => None,
        })
        .merge(&io.focus_changed.map(Turn::Focus))
        .merge(&io.close_requested.map(|()| Turn::Hide))
        .merge(&outcomes.filter_map(|o| (!matches!(o, Outcome::Failed(_))).then_some(Turn::Hide)));
        let window = turns.fold(Window { shown: self.shown, focused: false, showings: 0, asking: self.asking }, |w, t| w.turned(t).0);
        let turned = turns.snapshot(&window, |t, w| (w, w.turned(t)));
        let shows = turned.filter_map(|(before, (after, _))| (after.showings > before.showings).then_some(after));
        let hides = turned.filter_map(|(before, (_, hid))| hid.then_some(before));
        // Nothing would bring a hidden window back without the shortcut.
        let quit = hides.gate(&has_hotkeys.map(|h| !h)).map(|_| true).hold(false);

        // The apps: found again whenever one of the folders they are in
        // changes, as it happens, even while the list is showing; and each
        // time the list is shown, in case a change went unseen.
        let shown_again = only(ui, |m| matches!(m, Msg::Toggle).then_some(())).snapshot(&window, |(), w| w.shown && !w.asking).filter_map(|hides| (!hides).then_some(()));
        let found = shown_again.merge(&only(ui, |m| matches!(m, Msg::AppsChanged).then_some(()))).map(|()| Rc::new(apps::discover()));
        let apps = found.hold(Rc::new(self.apps));
        // Icons are read in the background; the list works without them.
        // Each is kept with the stamp of the copy it was read from, so that
        // an app put back in its place (reinstalled) has its icon read again.
        let icons = only(ui, |m| if let Msg::Icons(batch) = m { Some(batch) } else { None }).fold(Rc::new(HashMap::<PathBuf, (Option<SystemTime>, Image)>::new()), |icons, batch| {
            let mut icons = (**icons).clone();
            icons.extend(batch.into_iter().map(|(path, stamp, image)| (path, (stamp, image))));
            Rc::new(icons)
        });
        // Read on a thread: those that are all there first, then each that
        // is still being copied in once it is (or after half a minute).
        fn read_icons(list: Vec<AppEntry>, proxy: neo::Proxy<Msg>) {
            if list.is_empty() {
                return;
            }
            std::thread::spawn(move || {
                let (ready, waiting): (Vec<AppEntry>, Vec<AppEntry>) = list.into_iter().partition(apps::ready);
                let read = |a: &AppEntry| apps::icon(a).map(|i| (a.path.clone(), apps::stamp(a), i));
                for chunk in ready.chunks(24) {
                    let batch: Vec<_> = chunk.iter().filter_map(read).collect();
                    if !batch.is_empty() && !proxy.send(Msg::Icons(batch)) {
                        return;
                    }
                }
                let since = std::time::Instant::now();
                let mut waiting = waiting;
                while !waiting.is_empty() {
                    std::thread::sleep(std::time::Duration::from_millis(250));
                    let late = since.elapsed() > std::time::Duration::from_secs(30);
                    let (now, still): (Vec<AppEntry>, Vec<AppEntry>) = waiting.into_iter().partition(|a| late || apps::ready(a));
                    waiting = still;
                    let batch: Vec<_> = now.iter().filter(|a| a.path.exists()).filter_map(read).collect();
                    if !batch.is_empty() && !proxy.send(Msg::Icons(batch)) {
                        return;
                    }
                }
            });
        }
        let reader = Rc::new(std::cell::RefCell::new(None::<neo::Proxy<Msg>>));
        {
            let apps = apps.clone();
            let reader = reader.clone();
            io.started
                .listen(move |proxy| {
                    *reader.borrow_mut() = Some(proxy.clone());
                    read_icons((*apps.sample()).clone(), proxy.clone());
                    let tell = proxy.clone();
                    if let Err(e) = watch::watch(apps::folders, move || tell.send(Msg::AppsChanged)) {
                        eprintln!("launcher: {e}; new apps show the next time the list is shown");
                    }
                })
                .forever();
        }
        found
            .snapshot(&icons, |apps, icons| apps.iter().filter(|a| icons.get(&a.path).map(|(stamp, _)| *stamp) != Some(apps::stamp(a))).cloned().collect::<Vec<AppEntry>>())
            .listen(move |missing| {
                if let Some(proxy) = reader.borrow().clone() {
                    read_icons(missing, proxy);
                }
            })
            .forever();

        // What is typed, cleared each time the window is shown.
        let query = only(ui, |m| if let Msg::Query(q) = m { Some(q) } else { None }).merge(&shows.map(|_| String::new())).hold(self.query);
        // How often each app is opened: a fold over the apps opened.
        let launched = outcomes.filter_map(|o| if let Outcome::Launched(app) = o { Some(app) } else { None });
        let habits = launched.fold(self.habits, |h, app| {
            let mut h = h.clone();
            h.opened(&app.path, habit::now());
            h
        });
        // Kept on disk once they change, by the copy that runs for real.
        if register_hotkey {
            let habits = habits.clone();
            launched.listen(move |_| save_habits(&habits.sample())).forever();
        }
        // The best matches: a behavior of the apps, what is typed and the habits.
        let results = apps.zip(&query, |apps, q| (apps, q)).zip(&habits, |(apps, q), h| Rc::new(search(&apps, &q, &h))).cached();
        // The match chosen: back to the first whenever the matches are worked
        // out afresh, and moved by the arrows.
        let moves = only(ui, |m| if let Msg::Move(by) = m { Some(by) } else { None }).snapshot(&results.zip(&window, |r, w| (r.len(), w.asking)), |by, (n, asking)| (by, n, asking));
        let fresh = only(ui, |m| matches!(m, Msg::Query(_)).then_some(())).merge(&shows.map(|_| ()));
        let selected = moves.map(Some).merge(&fresh.map(|()| None)).fold(0usize, |sel, m| match m {
            Some((by, n, asking)) if n > 0 && !asking => (*sel as isize + by).rem_euclid(n as isize) as usize,
            Some(_) => *sel,
            None => 0,
        });

        // Opening an app, or asking Apollo, is done just after the moment
        // it is asked for; what came of it is an event of its own.
        let chosen = only(ui, |m| match m {
            Msg::Launch => Some(None),
            Msg::LaunchAt(row) => Some(Some(row)),
            _ => None,
        })
        .snapshot(&window.zip(&query, |w, q| (w.asking, q)), |row, (asking, q)| (row, asking, q))
        .snapshot(&selected.zip(&results, |s, r| (s, r)).zip(&apps, |(s, r), apps| (s, r, apps)), |(row, asking, q), (sel, results, apps)| match row {
            None if asking => Some(Err(q.trim().to_owned())),
            row => results.get(row.unwrap_or(sel)).and_then(|i| apps.get(*i)).cloned().map(Ok),
        })
        .filter_map(|c| c);
        {
            let send = outcomes_sink.clone();
            chosen
                .listen(move |c| match c {
                    Ok(app) => send.send(match apps::launch(&app) {
                        Ok(()) => Outcome::Launched(app),
                        Err(e) => Outcome::Failed(format!("Could not open {}: {e}", app.name)),
                    }),
                    Err(question) if question.is_empty() => {}
                    // Tests must not start Apollo.
                    Err(question) => send.send(match if cfg!(test) { Ok(()) } else { neo_desktop::apollo::ask(&question) } {
                        Ok(()) => Outcome::Asked(question),
                        Err(e) => Outcome::Failed(format!("Could not ask Apollo: {e}")),
                    }),
                })
                .forever();
        }

        // Started again on the version installed, as NeoToolbox's Restart
        // button asks. Nothing holds it: there is no work under way to lose.
        only(ui, |m| matches!(m, Msg::Restart).then_some(()))
            .listen(|()| {
                neo_desktop::update::restart_when_free();
            })
            .forever();

        // What went wrong last, until what is typed or a new showing.
        let control = shared.control.clone();
        let failures = shared.poll.delay().filter_map(move |()| control.with(|c| c.take_failure()));
        let error = outcomes
            .filter_map(|o| if let Outcome::Failed(e) = o { Some(Some(e)) } else { None })
            .merge(&failures.map(Some))
            .merge(&only(ui, |m| matches!(m, Msg::Query(_)).then_some(None)))
            .merge(&shows.map(|_| None))
            .hold(None);

        // Asked by name: the matches listed, the best first.
        let asked = only(ui, |m| if let Msg::Matches(r) = m { Some(r) } else { None });
        shared.answer(&asked, &results.zip(&apps, |r, apps| (r, apps)), |(results, apps)| {
            json!(results.iter().filter_map(|i| apps.get(*i)).map(|a| json!({ "name": a.name, "path": a.path.display().to_string(), "place": a.place })).collect::<Vec<_>>())
        });

        // What happened, for `neo watch` and hooks.
        shared.emit(&shows, "shown", |w| json!({ "asking": w.asking }));
        shared.emit(&hides.filter(|before| before.shown), "hidden", |_| json!({}));
        shared.emit(&launched, "launched", |app| json!({ "app": app.name, "path": app.path.display().to_string() }));
        shared.emit(&outcomes.filter_map(|o| if let Outcome::Asked(q) = o { Some(q) } else { None }), "asked", |question| json!({ "question": question }));

        // The display it is on, and how many of the system's pixels make
        // one of its own there.
        let on = io.geometry.map(|g| (g.screen, g.scale)).hold((Rect::ZERO, 0.0));
        // The display being worked on when the window was called up, which
        // it comes up on, wherever it was before.
        let called_on = shows.snapshot(&on, move |_, (_, scale)| active_display(scale)).hold(None);
        let screen = on.zip(&called_on, |(screen, _), called_on| called_on.unwrap_or(screen));
        let window_state = window.zip(&screen, |w, s| w.state(s));

        let screen_parts = window
            .zip(&query, |w, q| (w, q))
            .zip(&results.zip(&selected, |r, s| (r, s)), |a, b| (a, b))
            .zip(&apps.zip(&icons, |a, i| (a, i)), |a, b| (a, b))
            .zip(&error.zip(&has_hotkeys, |e, h| (e, h)), |(((window, query), (results, selected)), (apps, icons)), (error, hotkeys)| Screen { window, query, results, selected, apps, icons, error, hotkeys });
        let view = screen_parts.map(|s| s.view());

        let mut out = Outputs::new(view);
        out.title = Behavior::constant("Launcher".into());
        out.window = WindowSettings { size: Size::new(WIDTH, HEIGHT), min_size: Some(Size::new(WIDTH, ASK_HEIGHT)), resizable: false, app_id: Some("org.neo.Launcher".into()), skip_taskbar: true, ..Default::default() };
        out.window_state = window_state;
        // Closing the window puts it away; the launcher stays.
        out.keep_open = Behavior::constant(true);
        out.should_exit = quit;
        out.on_key = shared.on_key(|k| match k.key {
            Key::Up => Some(Msg::Move(-1)),
            Key::Down | Key::Tab => Some(Msg::Move(1)),
            Key::Enter => Some(Msg::Launch),
            Key::Escape => Some(Msg::Hide),
            _ => None,
        });
        // The launcher floats over anything, so it stays opaque and readable.
        let theme = shared.theme(&io).map(|mut theme| {
            theme.glass.enabled = false;
            theme
        });
        neo::themed(&mut out, &theme);
        (out, Running { window, query, apps, results, selected, error, shared })
    }
}

/// The display being worked on, where the system says. It is given in the
/// system's pixels, made the window's own at the scale it is at now, as
/// they are turned back when it is put there.
fn active_display(scale: f32) -> Option<Rect> {
    if scale <= 0.0 {
        return None;
    }
    #[cfg(test)]
    let active = tests::ACTIVE.get();
    #[cfg(not(test))]
    let active = neo_desktop::displays::active();
    active.map(|(x, y, w, h)| Rect::new(x as f32 / scale, y as f32 / scale, w as f32 / scale, h as f32 / scale))
}

fn only<T: Clone + 'static>(event: &frp::Event<Msg>, f: impl Fn(Msg) -> Option<T> + 'static) -> frp::Event<T> {
    event.filter_map(f)
}

/// Registers the shortcuts that bring the launcher up from anywhere, which
/// send it `Toggle` or `ToggleAsk` through `proxy`.
fn register_hotkeys(proxy: Proxy<Msg>) -> Option<GlobalHotKeyManager> {
    let modifier = if cfg!(target_os = "macos") { HotMods::SUPER } else { HotMods::CONTROL };
    let (apps, ask) = (HotKey::new(Some(modifier), Code::Quote), HotKey::new(Some(modifier | HotMods::SHIFT), Code::KeyA));
    let manager = GlobalHotKeyManager::new().and_then(|m| m.register(apps).map(|_| m)).ok()?;
    // The bar for Apollo is a second key; without it the first still works.
    let _ = manager.register(ask);
    let ask = ask.id();
    GlobalHotKeyEvent::set_event_handler(Some(move |e: GlobalHotKeyEvent| {
        if e.state() == HotKeyState::Pressed {
            proxy.send(if e.id() == ask { Msg::ToggleAsk } else { Msg::Toggle });
        }
    }));
    Some(manager)
}

/// Everything the window shows, at one moment.
struct Screen {
    window: Window,
    query: String,
    results: Rc<Vec<usize>>,
    selected: usize,
    apps: Rc<Vec<AppEntry>>,
    icons: Rc<HashMap<PathBuf, (Option<SystemTime>, Image)>>,
    error: Option<String>,
    hotkeys: bool,
}

impl Screen {
    fn view(&self) -> Element<Msg> {
        let asking = self.window.asking;
        // A new key each showing gives the field focus again, with its text selected away.
        let field = text_input(if asking { "Ask Apollo" } else { "Search apps" }, self.query.clone()).on_input(Msg::Query).on_submit(Msg::Launch).on_cancel(Msg::Hide).on_arrow(|by| Msg::Move(by as isize)).autofocus(true);
        let glyph = if asking { icon(icons::SPARKLES).size(20.0).tone(Tone::Accent) } else { icon(icons::SEARCH).size(20.0).tone(Tone::Muted) };
        let search = row().spacing(12.0).align(Align::Center).width(Length::Fill).padding([18.0, 12.0]).push(glyph).push(Element::from(field).key(self.window.showings));
        // Asking Apollo, the window is the field and a line under it; the
        // answer comes in Apollo's own window.
        if asking {
            let hint = match &self.error {
                Some(e) => text(e.clone()).role(TextRole::Caption).tone(Tone::Bad),
                None => text(format!("↵ ask, and Apollo opens with the answer   esc close   {ASK_SHORTCUT} show or hide")).role(TextRole::Caption).tone(Tone::Faint),
            };
            return container(column().width(Length::Fill).height(Length::Fill).push(search).push(Divider::horizontal()).push(container(hint).padding([18.0, 10.0]).width(Length::Fill))).surface(Surface::Card).radius(16.0).width(Length::Fill).height(Length::Fill).into();
        }

        let loose = !self.query.trim().is_empty() && self.results.first().is_some_and(|i| fuzzy::score(&self.query, &self.apps[*i].name).0 <= fuzzy::LOOSE + 10_000);
        let mut list = column().spacing(2.0).width(Length::Fill).padding([8.0, 6.0]);
        for (row_index, app_index) in self.results.iter().enumerate() {
            let app = &self.apps[*app_index];
            let picture_or_glyph: Element<Msg> = match self.icons.get(&app.path).map(|(_, image)| image) {
                Some(image) => picture(image).width(30.0).height(30.0).into(),
                None => container(icon(icons::APP_WINDOW).size(20.0).tone(Tone::Muted)).width(30.0).height(30.0).center().into(),
            };
            let content = row().spacing(12.0).align(Align::Center).width(Length::Fill).push(picture_or_glyph).push(text(app.name.clone()).role(TextRole::Strong).no_wrap().width(Length::Fill)).push(text(app.place.clone()).role(TextRole::Caption).tone(Tone::Muted).no_wrap());
            list = list.push(Button::new(content).kind(ButtonKind::Ghost).selected(row_index == self.selected).padding([12.0, 0.0]).width(Length::Fill).height(ROW_H - 2.0).align_x(Align::Start).on_press(Msg::LaunchAt(row_index)));
        }
        if self.results.is_empty() {
            list = list.push(container(text("No apps were found on this computer.").tone(Tone::Muted)).padding(16.0));
        }

        let hint = if let Some(e) = &self.error {
            text(e.clone()).role(TextRole::Caption).tone(Tone::Bad)
        } else if loose {
            text("Nothing matches exactly. These are the closest.").role(TextRole::Caption).tone(Tone::Muted)
        } else if self.hotkeys {
            text(format!("↵ open   ↑↓ choose   esc close   {SHORTCUT} show or hide")).role(TextRole::Caption).tone(Tone::Faint)
        } else {
            text("↵ open   ↑↓ choose   esc close").role(TextRole::Caption).tone(Tone::Faint)
        };
        let footer = container(hint).padding([18.0, 10.0]).width(Length::Fill);

        container(column().width(Length::Fill).height(Length::Fill).push(search).push(Divider::horizontal()).push(container(list).width(Length::Fill).height(Length::Fill)).push(Divider::horizontal()).push(footer)).surface(Surface::Card).radius(16.0).width(Length::Fill).height(Length::Fill).into()
    }
}

/// Keeps the launcher starting at login, for an installed copy, so the
/// shortcut works after a restart, unless `settings` (its settings file's
/// `launch-at-startup`, with the blocks and rules that hold laid over it)
/// turns it off. `launcher.conf` can turn it off too, with
/// `launch-at-startup = false`.
fn keep_at_startup(settings: bool) {
    let installed = std::env::current_exe().is_ok_and(|p| !p.components().any(|c| c.as_os_str() == "target"));
    if !installed {
        return;
    }
    // Turned off in `launcher.conf`; Settings and `neo.toml` are asked by `keep`.
    let old = std::fs::read_to_string(neo_desktop::config_dir().join("launcher.conf")).unwrap_or_default().lines().any(|l| l.replace(' ', "") == "launch-at-startup=false");
    let Ok(program) = std::env::current_exe() else { return };
    let _ = neo_desktop::autostart::keep(&neo_desktop::autostart::Entry { id: "org.neo.Launcher", name: "Launcher", program: &program, args: &["--hidden"] }, settings && !old);
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Some(i) = args.iter().position(|a| a == "--snapshot") {
        snapshots(PathBuf::from(args.get(i + 1).cloned().unwrap_or_else(|| "target/snapshots".into())));
        return;
    }
    let mut app = Launcher::new(true, apps::discover(), load_habits());
    app.shown = !args.iter().any(|a| a == "--hidden");
    // `neo-launcher --ask` opens as the bar for asking Apollo: for a window
    // manager's own key binding, where this cannot bind one itself.
    app.asking = args.iter().any(|a| a == "--ask");
    if let Err(e) = neo::run_reactive(app) {
        eprintln!("neo-launcher: {e}");
        std::process::exit(1);
    }
}

fn harness(app: Launcher, size: Size) -> neo::testing::ReactiveHarness<Launcher> {
    neo::testing::reactive(app, size).expect("GPU")
}

fn snapshots(dir: PathBuf) {
    std::fs::create_dir_all(&dir).expect("create snapshot dir");
    for (name, query, scheme) in [("launcher-empty", "", neo_desktop::SchemePref::Light), ("launcher-search", "sys", neo_desktop::SchemePref::Dark), ("launcher-closest", "fierfx", neo_desktop::SchemePref::Dark)] {
        let mut app = Launcher::new(false, apps::discover(), Habits::default());
        app.desktop.appearance.scheme = scheme;
        let mut h = harness(app, Size::new(WIDTH, HEIGHT));
        h.app_mut().send(Msg::Query(query.into()));
        // The icons arrive from a worker.
        for _ in 0..60 {
            std::thread::sleep(std::time::Duration::from_millis(25));
            h.advance(std::time::Duration::from_millis(25));
        }
        let path = dir.join(format!("{name}.png"));
        h.save_png(&path, 1.0).expect("write png");
        println!("wrote {}", path.display());
    }
    // The bar for asking Apollo.
    let mut app = Launcher::new(false, vec![], Habits::default());
    app.desktop.appearance.scheme = neo_desktop::SchemePref::Dark;
    app.asking = true;
    app.query = "which photos show a girl with pink hair?".into();
    let mut h = harness(app, Size::new(WIDTH, ASK_HEIGHT));
    let path = dir.join("launcher-ask.png");
    h.save_png(&path, 2.0).expect("write png");
    println!("wrote {}", path.display());
}

#[cfg(test)]
mod tests {
    use super::*;
    use neo::testing::ReactiveHarness;
    use armature::App as _;
    use neo::WindowGeometry;

    thread_local! {
        /// What the system says the display being worked on is.
        pub static ACTIVE: Cell<Option<(i32, i32, i32, i32)>> = const { Cell::new(None) };
    }

    fn app(name: &str) -> AppEntry {
        AppEntry { name: name.into(), path: PathBuf::from(format!("/Applications/{name}.app")), place: "Applications".into(), exec: None, icon: None }
    }

    fn six() -> Vec<AppEntry> {
        ["Safari", "Firefox", "Finder", "Notes", "Calendar", "Calculator"].map(app).to_vec()
    }

    fn launcher() -> Launcher {
        Launcher::new(false, six(), Habits::default())
    }

    fn run(l: Launcher) -> ReactiveHarness<Launcher> {
        harness(l, Size::new(WIDTH, HEIGHT))
    }

    fn names(h: &ReactiveHarness<Launcher>) -> Vec<String> {
        let (results, apps) = (h.app().handle().results.sample(), h.app().handle().apps.sample());
        results.iter().map(|i| apps[*i].name.clone()).collect()
    }

    fn window(h: &ReactiveHarness<Launcher>) -> Window {
        h.app().handle().window.sample()
    }

    fn selected(h: &ReactiveHarness<Launcher>) -> usize {
        h.app().handle().selected.sample()
    }

    fn query(h: &ReactiveHarness<Launcher>) -> String {
        h.app().handle().query.sample()
    }

    #[test]
    fn the_other_key_turns_the_window_into_a_bar_for_asking_apollo() {
        let mut h = run(launcher());
        h.app_mut().send(Msg::Hide);
        h.app_mut().send(Msg::ToggleAsk);
        assert!(window(&h).shown && window(&h).asking);
        assert_eq!(h.window_state().size, Some(Size::new(WIDTH, ASK_HEIGHT)), "only the field and a line, not the list of apps");
        // What is typed is not a search for apps, and nothing is asked with nothing typed.
        h.app_mut().send(Msg::Query("which photos show a dog?".into()));
        h.app_mut().send(Msg::Move(1));
        assert_eq!(selected(&h), 0);
        h.render(1.0);
        h.app_mut().send(Msg::Query("   ".into()));
        h.app_mut().send(Msg::Launch);
        assert!(window(&h).shown, "nothing to ask: it stays");
        let (tx, rx) = std::sync::mpsc::channel();
        h.app().handle().shared.control.with(|c| c.watch(tx));
        h.app_mut().send(Msg::Query("which photos show a dog?".into()));
        h.app_mut().send(Msg::Launch);
        assert!(!window(&h).shown && h.app().handle().error.sample().is_none(), "asked, it is put away and Apollo takes over");
        let said: Vec<String> = rx.try_iter().collect();
        assert!(said.len() == 2 && said[0].contains("launcher.asked") && said[0].contains("a dog?") && said[1].contains("launcher.hidden"), "{said:?}");
        // Its key again puts it away; the apps' key from it brings the list, and back.
        h.app_mut().send(Msg::ToggleAsk);
        h.app_mut().send(Msg::ToggleAsk);
        assert!(!window(&h).shown);
        h.app_mut().send(Msg::ToggleAsk);
        h.app_mut().send(Msg::Toggle);
        assert!(window(&h).shown && !window(&h).asking && h.window_state().size == Some(Size::new(WIDTH, HEIGHT)));
        h.app_mut().send(Msg::ToggleAsk);
        assert!(window(&h).shown && window(&h).asking && query(&h).is_empty());
    }

    /// NeoToolbox's Restart button runs this. Nothing holds it: the
    /// Launcher has no work under way that a restart would cut short.
    #[test]
    fn can_be_restarted_from_neo_toolbox() {
        let run = neo_desktop::control::Invocation::new("launcher.updates.restart");
        assert!(matches!(commands().resolve(&run), Ok(Msg::Restart)));
    }

    #[test]
    fn every_command_that_takes_nothing_can_be_run() {
        let all = commands();
        for info in all.commands().filter(|i| i.args.is_empty()) {
            assert!(all.resolve(&neo_desktop::control::Invocation::new(&info.name)).is_ok(), "{}", info.name);
        }
    }

    #[test]
    fn a_command_can_open_a_match_by_its_place_in_the_list() {
        let mut run = neo_desktop::control::Invocation::new("launcher.open-match");
        run.args = vec![json!(2)];
        assert!(matches!(commands().resolve(&run), Ok(Msg::LaunchAt(1))));
        run.args = vec![];
        assert!(commands().resolve(&run).is_err(), "it needs to know which");
    }

    #[test]
    fn a_typed_command_refuses_a_bad_argument_and_says_why() {
        let run = |name: &str, args: Vec<serde_json::Value>| commands().resolve(&neo_desktop::control::Invocation { name: name.into(), args }).err();
        assert_eq!(run("launcher.open-match", vec![json!(1.5)]).as_deref(), Some("launcher.open-match's argument 1 (n) should be a whole number, not 1.5 (launcher.open-match N)"));
        assert_eq!(run("launcher.move", vec![json!("down")]).as_deref(), Some("launcher.move's argument 1 (n) should be a whole number, not “down” (launcher.move N)"));
        assert!(run("launcher.search", vec![json!("a"), json!("b")]).unwrap().contains("at most 1 argument"));
        for info in commands().commands() {
            assert!(info.effect.is_some() && info.params.is_some(), "{} is typed and says its effect", info.name);
        }
    }

    #[test]
    fn the_matches_listed_are_answered_best_first() {
        let mut h = run(launcher());
        h.app_mut().send(Msg::Query("fi".into()));
        let (m, answer) = h.app().handle().shared.control.with(|c| c.commands().resolve_asking(&neo_desktop::control::Invocation::new("launcher.matches"))).unwrap();
        h.app_mut().send(m);
        let got = answer.unwrap().wait().unwrap();
        let listed: Vec<_> = got.as_array().unwrap().iter().map(|a| a["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(listed, names(&h), "as the list shows them");
        assert_eq!(&listed[..2], ["Finder", "Firefox"]);
        assert!(got[0]["path"].is_string() && got[0]["place"].is_string(), "{got}");
    }

    #[test]
    fn typing_narrows_and_there_is_always_a_first_answer() {
        let mut h = run(launcher());
        assert_eq!(names(&h), ["Calculator", "Calendar", "Finder", "Firefox", "Notes", "Safari"], "nothing typed: by name");
        h.app_mut().send(Msg::Query("fi".into()));
        assert_eq!(&names(&h)[..2], ["Finder", "Firefox"]);
        h.app_mut().send(Msg::Move(1));
        h.app_mut().send(Msg::Query("qqfirefoxx".into()));
        assert_eq!(names(&h)[0], "Firefox", "no exact match, so the closest");
        assert_eq!(selected(&h), 0, "the choice goes back to the first");
    }

    #[test]
    fn arrow_keys_move_the_selection_while_the_search_field_has_focus() {
        let mut h = harness(launcher(), Size::new(640.0, 420.0));
        h.render(1.0);
        let none = neo::Modifiers::default();
        h.type_text("c");
        assert_eq!(query(&h), "c", "the field has focus, so typing searches");
        h.key(neo::Key::Down, none);
        assert_eq!(selected(&h), 1);
        h.key(neo::Key::Down, none);
        assert_eq!(selected(&h), 2);
        h.key(neo::Key::Up, none);
        assert_eq!(selected(&h), 1);
        h.key(neo::Key::Tab, none);
        assert_eq!(selected(&h), 2, "Tab moves down too");
        assert_eq!(query(&h), "c", "and none of them edit the text");
    }

    #[test]
    fn the_arrows_wrap_and_habits_break_ties() {
        let mut h = run(launcher());
        h.app_mut().send(Msg::Move(-1));
        assert_eq!(selected(&h), 5, "up from the top goes to the bottom");
        h.app_mut().send(Msg::Move(1));
        assert_eq!(selected(&h), 0);
        // "cal" fits Calendar and Calculator about as well; the one used more wins.
        h.app_mut().send(Msg::Query("cal".into()));
        assert_eq!(names(&h)[0], "Calendar");
        let mut habits = Habits::default();
        for _ in 0..9 {
            habits.opened(&app("Calculator").path, habit::now());
        }
        let mut h = run(Launcher::new(false, six(), habits));
        h.app_mut().send(Msg::Query("cal".into()));
        assert_eq!(names(&h)[0], "Calculator");
        // But a habit does not beat typing a different app's name.
        h.app_mut().send(Msg::Query("calendar".into()));
        assert_eq!(names(&h)[0], "Calendar");
    }

    #[test]
    fn with_nothing_typed_what_is_opened_most_and_latest_comes_first() {
        let apps = six();
        let names = |h: &Habits| search(&apps, "", h).into_iter().map(|i| apps[i].name.as_str()).collect::<Vec<_>>();
        let mut habits = Habits::default();
        assert_eq!(names(&habits), ["Calculator", "Calendar", "Finder", "Firefox", "Notes", "Safari"], "nothing opened yet: by name");
        let (now, day) = (habit::now(), 24 * 3600);
        // Notes every day this week; Safari five times a month ago; Finder once yesterday.
        for d in 0..7 {
            habits.opened(&app("Notes").path, now - d * day);
        }
        for _ in 0..5 {
            habits.opened(&app("Safari").path, now - 30 * day);
        }
        habits.opened(&app("Finder").path, now - day);
        assert_eq!(names(&habits), ["Notes", "Finder", "Safari", "Calculator", "Calendar", "Firefox"], "the daily one, then yesterday's, then last month's, then the rest by name");
        // Opening one moves it up at once.
        habits.opened(&app("Firefox").path, now);
        habits.opened(&app("Firefox").path, now);
        assert_eq!(names(&habits)[..2], ["Notes", "Firefox"]);
    }

    #[test]
    fn the_matches_are_a_behavior_of_the_apps_what_is_typed_and_the_habits() {
        let mut h = run(launcher());
        let results = h.app().handle().results.clone();
        let before = results.version();
        // Moving the choice works nothing out again.
        h.app_mut().send(Msg::Move(1));
        assert_eq!(results.version(), before);
        h.app_mut().send(Msg::Query("no".into()));
        assert!(results.version() > before);
        assert_eq!(names(&h)[0], "Notes");
    }

    #[test]
    fn hiding_without_a_shortcut_quits_and_showing_starts_fresh() {
        let mut h = run(launcher());
        h.app_mut().send(Msg::Query("saf".into()));
        h.app_mut().send(Msg::Hide);
        assert!(!h.window_state().visible);
        assert!(h.should_exit(), "nothing could bring it back");
        h.app_mut().send(Msg::Toggle);
        assert!(query(&h).is_empty() && h.window_state().visible && window(&h).showings == 1);
        // Losing focus puts the launcher away, but only once it has had focus:
        // a window opening behind another app is told "not focused" at once.
        let mut h = run(launcher());
        h.set_window_focused(false);
        assert!(h.window_state().visible, "never focused, so it stays");
        h.set_window_focused(true);
        h.set_window_focused(false);
        assert!(!h.window_state().visible, "the user clicked elsewhere");
        // Closing the window puts it away too, and the app knows not to end.
        let mut h = run(launcher());
        assert!(!h.close(), "it stays running");
        assert!(!h.window_state().visible);
    }

    #[test]
    fn sits_centred_in_the_upper_part_of_the_screen() {
        let h = run(launcher());
        assert_eq!(h.window_state().position, None, "until the screen is known");
        let w = Window::default();
        assert_eq!(w.state(Rect::new(0.0, 0.0, 1512.0, 982.0)).position, Some(Point::new(436.0, 216.0)));
    }

    #[test]
    fn comes_up_on_the_display_it_was_called_on() {
        let mut h = run(launcher());
        let left = WindowGeometry { frame: Rect::ZERO, screen: Rect::new(-1512.0, 0.0, 1512.0, 982.0), scale: 2.0 };
        h.app_mut().on_window_geometry(left);
        assert_eq!(h.window_state().position, Some(Point::new(-1076.0, 216.0)), "where it is, until it is called up");
        h.app_mut().send(Msg::Hide);
        // Called up on the display to the right, while it was last on the
        // left one. The system says it in its own pixels, two to one here.
        ACTIVE.set(Some((0, 0, 3024, 1964)));
        h.app_mut().send(Msg::Toggle);
        assert_eq!(h.window_state().position, Some(Point::new(436.0, 216.0)));
        // Its report of where it was before does not take it back.
        h.app_mut().on_window_geometry(left);
        assert_eq!(h.window_state().position, Some(Point::new(436.0, 216.0)));
        // Where the system does not say, it stays on the display it is on.
        ACTIVE.set(None);
        h.app_mut().send(Msg::Hide);
        h.app_mut().send(Msg::Toggle);
        assert_eq!(h.window_state().position, Some(Point::new(-1076.0, 216.0)));
    }
}
