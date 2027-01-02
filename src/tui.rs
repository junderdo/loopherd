//! `loopherd view`: the herd view, live.

mod detail;
pub mod followed;
mod gates;
pub mod mail;
mod since;
pub mod theme;
mod ticker;
mod title;
mod transcripts;
pub(crate) mod watcher;

use std::cell::Cell;
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, anyhow};
use ratatui::backend::Backend;
use ratatui::buffer::Buffer;
use ratatui::crossterm::event::{
    self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Flex, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Paragraph, Widget};
use ratatui::{Frame, Terminal};

use crate::authority::{Authority, ShepherdRecord};
use crate::herd;
use crate::herd_view::{Member, Options, RunningSubagent, Shepherd, ShepherdState, Stray};
use crate::herdr::events::Subscriber;
use crate::herdr::{AgentStatus, Herdr};
use crate::ledger::Ledger;
use crate::pause::Pauses;
use crate::sharing::Tag;
use crate::shepherd_pane::{self, Summoned, Switch, ViewPane};
use crate::shepherds::{Checks, Shepherds, mark_watched};
use crate::status::{
    Read, Subagents, aligned, mark_lead_waits, read, row, sections, stray_lines, widths,
};
use crate::watch::WatchLocks;
use followed::Followed;
use gates::Gates;
use mail::{Mail, Waiting, active, waiting};
use since::{Since, Staleness, Unwatched, staleness};
use theme::{Palette, Theme};
use title::Outlines;
use transcripts::Transcripts;
use watcher::{Signal, Watch, watch};

const POLL: Duration = Duration::from_secs(2);
/// The ledger and mailbox push no events, so a read still comes this often
/// while herdr's events cover agent status.
const SUBSCRIBED_POLL: Duration = Duration::from_secs(10);
/// How long the loop waits for a key before checking replies and signals.
const TICK: Duration = Duration::from_millis(100);
/// Wide enough for `for 59m`, so the columns don't jump when a time appears.
const TIME_WIDTH: usize = 7;
/// The shortest terminal that shows the event ticker.
const TICKER_MIN_HEIGHT: u16 = 16;
/// Body rows below which the quiet herd drops its sheep for just the line.
const QUIET_SHEEP_MIN_HEIGHT: u16 = 10;
/// The shortest body that gives its last row to the line under the sheep:
/// the line and a one-row herd's box.
const AT_REST_LINE_MIN_HEIGHT: u16 = 5;
/// The install splash's largest sheep, grazing.
const SHEEP: [&str; 4] = [
    " ▄█▄█▄█▄█▄",
    "▐█████████▌",
    " ▀█████████▄▄",
    "  ▌▐    ▌▐▓o▌",
];
/// Over a member's cells, the time's column left blank.
const HEADINGS: [&str; 6] = ["NAME", "STATUS", "", "PR", "BRANCH", "PANE"];
/// Where the CONTEXT column goes when any row has a gauge: after the status time.
const GAUGE: usize = 3;
/// The branch's leading characters the list must show for the detail to go beside it.
const BRANCH_SHOWN: usize = 8;

/// A member's STATUS suffix while a lead's reviewer checks its PR.
const REVIEWER_RUNNING: &str = " · reviewer running";
/// The narrowest detail that goes beside the list.
const DETAIL_BESIDE_MIN_WIDTH: u16 = 40;

/// Work for the reader thread: anything that touches herdr or the ledger,
/// which can hang, so the input loop never does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    Read(Options),
    Focus(String),
    SaveTheme(Palette),
    Shepherd(Summon),
    SwitchLayout,
}

/// Which shepherd `s` brings up.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Summon {
    /// The one whose row is selected.
    Named(String),
    /// The one over the selected row's herd, or the view's cwd without one (D360).
    Over(Option<String>),
}

pub enum Response {
    Read(Options, Result<Box<(Read, Mail, Outlines, Gates)>>),
    Focus(String, Result<()>),
    SavedTheme(Result<()>),
    /// The shepherd `s` brought up, and how.
    Shepherd(String, Result<Summoned>),
    SwitchedLayout(Result<Switch>),
}

/// Where the reader finds what isn't in herdr or the ledger.
pub struct Dirs {
    /// The mailboxes' directory on this machine, for the paths a warning names.
    pub local_mailboxes: PathBuf,
    pub herds: herd::Paths,
    pub watch_locks: WatchLocks,
    /// config.toml, where a theme picked with `t` is saved.
    pub config: PathBuf,
    /// The config file herdr reads, which the `herdr` theme follows; `None`
    /// when the environment names no place for it.
    pub herdr_config: Option<PathBuf>,
    /// The pane `s` splits a shepherd off; `None` in a popup, which has no pane.
    pub view_pane: Option<ViewPane>,
    /// The view's workspace cwd, which picks the shepherd `s` brings up
    /// when the selected row is in no herd.
    pub cwd: PathBuf,
    /// The herds this machine follows, if any.
    pub followed: Option<Followed>,
}

pub fn serve(
    request: Request,
    herdr: &dyn Herdr,
    authority: &dyn Authority,
    dirs: &Dirs,
    transcripts: &mut Transcripts,
) -> Response {
    let ledger = authority.ledger();
    match request {
        Request::Read(options) => {
            let subagents = Subagents {
                mailboxes: authority.mailboxes(),
                now: SystemTime::now(),
            };
            let pauses = Pauses {
                store: authority.paused(),
                herds: authority.herds(),
            };
            let shepherds = Shepherds {
                herds: Some(&*dirs.herds.definitions),
                followed: &(dirs.followed.as_ref())
                    .map(Followed::shepherds)
                    .unwrap_or_default(),
                checks: Some(Checks {
                    record: authority.shepherd(),
                    procs: &crate::process::ProcFs,
                }),
            };
            let read = read(
                herdr,
                ledger,
                &pauses,
                options,
                Some(&subagents),
                Some(&shepherds),
            )
            .map(|mut read| {
                mark_watched(&mut read.view, &dirs.watch_locks);
                // Unreadable herd files are already reported by `Outlines`.
                mark_lead_waits(&mut read.view, Some(&dirs.herds), SystemTime::now());
                let mut mail = Mail::read(authority.mailboxes(), &dirs.local_mailboxes, &read.view);
                mail.read_tails(herdr, &read.view);
                read_turns(&mut mail, &read, &dirs.herds, transcripts);
                let outlines = Outlines::read(&dirs.herds, &read.view);
                let heads = branch_heads(ledger);
                let gates = Gates::read(&dirs.herds, &read.view, &heads, SystemTime::now());
                // Last, so nothing above acts on them or looks for their files here.
                if let Some(followed) = &dirs.followed {
                    followed.add_to(&mut read, &mut mail, options);
                }
                Box::new((read, mail, outlines, gates))
            });
            Response::Read(options, read)
        }
        Request::Focus(pane) => {
            let result = herdr.focus(&pane);
            Response::Focus(pane, result)
        }
        Request::SaveTheme(palette) => save_theme(&dirs.config, palette),
        Request::Shepherd(summon) => {
            let name = match summon {
                Summon::Named(name) => name,
                Summon::Over(herd) => {
                    shepherd_pane::shepherd_for(&dirs.herds, herd.as_deref(), &dirs.cwd)
                }
            };
            let named = (name != crate::context::SHEPHERD).then(|| authority.shepherd().of(&name));
            let summoned = shepherd_pane::summon(
                herdr,
                &crate::process::ProcFs,
                named.as_deref().unwrap_or(authority.shepherd()),
                dirs.view_pane.as_ref(),
                crate::config::view_layout(&dirs.config).0,
            );
            Response::Shepherd(name, summoned)
        }
        Request::SwitchLayout => {
            Response::SwitchedLayout(switch_layout(herdr, authority.shepherd(), dirs))
        }
    }
}

/// Gives `mail` the last turn in the live transcript of each member this
/// machine runs, with the limit its Stop hook would hold it to.
fn read_turns(mail: &mut Mail, read: &Read, herds: &herd::Paths, transcripts: &mut Transcripts) {
    let names = active(&read.view)
        .filter(|m| m.host.is_none())
        .map(|m| m.name.as_str());
    let turns = transcripts.turns(&read.entries, names, &herds.claude_dir());
    mail.due = transcripts.due;
    // Members share templates and models, so each limit is read once.
    let mut limits = BTreeMap::new();
    mail.read_turns(turns, &mut |name, model| {
        let member = &read.entries[name];
        let key = (
            member.herd.clone(),
            member.template.clone(),
            member.is_lead(),
            model.map(str::to_string),
        );
        *limits.entry(key).or_insert_with(|| {
            herd::context_limit(herds, member, model)
                .map_or(crate::context::FALLBACK_LIMIT, |limit| limit.tokens)
        })
    });
}

/// Each worker's local and origin branch heads, by git in its record's repo,
/// and from the ref files of its clone, which keeps refs of its own: a gated
/// commit is one of them. Detached or unknown branches have none.
fn branch_heads(ledger: &dyn Ledger) -> impl Fn(&Member) -> Vec<String> + '_ {
    let repos = std::cell::OnceCell::new();
    move |member| {
        let repos: &BTreeMap<String, PathBuf> = repos.get_or_init(|| {
            ledger
                .entries()
                .unwrap_or_default()
                .into_iter()
                .map(|(name, record)| (name, record.repo))
                .collect()
        });
        let Some(branch) = member.branch.as_deref().filter(|b| *b != "detached") else {
            return vec![];
        };
        let refs = [
            format!("refs/heads/{branch}"),
            format!("refs/remotes/origin/{branch}"),
        ];
        let mut args = vec!["for-each-ref", "--format=%(objectname)"];
        args.extend(refs.iter().map(String::as_str));
        let mut heads: Vec<String> = repos
            .get(&member.name)
            .and_then(|repo| crate::worktree::git(repo, &args).ok())
            .map(|out| out.lines().map(str::to_string).collect())
            .unwrap_or_default();
        if let Some(clone) = &member.worktree_path {
            heads.extend(crate::worktree::clone_heads(clone, branch));
        }
        heads.sort();
        heads.dedup();
        heads
    }
}

/// Switches the shepherd and the view to the other layout and saves it.
fn switch_layout(herdr: &dyn Herdr, shepherd: &dyn ShepherdRecord, dirs: &Dirs) -> Result<Switch> {
    let from = crate::config::view_layout(&dirs.config).0;
    let switched = shepherd_pane::switch_layout(
        herdr,
        &crate::process::ProcFs,
        shepherd,
        dirs.view_pane.as_ref(),
        from,
    )?;
    if let Switch::Switched(to) = &switched {
        crate::config::set(&dirs.config, "view.layout", to.name())
            .with_context(|| format!("switched to {}, but saving it failed", to.name()))?;
    }
    Ok(switched)
}

/// Serves requests in order on its own thread until the sender drops.
fn spawn_reader<H, A>(herdr: H, authority: A, dirs: Dirs) -> (Sender<Request>, Receiver<Response>)
where
    H: Herdr + Send + 'static,
    A: Authority + Send + 'static,
{
    let (requests, inbox) = mpsc::channel();
    let (outbox, responses) = mpsc::channel();
    std::thread::spawn(move || {
        let mut transcripts = Transcripts::new(crate::background::all_backgrounded, Instant::now);
        for request in inbox {
            if outbox
                .send(serve(request, &herdr, &authority, &dirs, &mut transcripts))
                .is_err()
            {
                break;
            }
        }
    });
    (requests, responses)
}

/// The app in `config`'s saved palette, noting why when it or the layout
/// falls back.
fn opening(
    options: Options,
    theme: Theme,
    config: &std::path::Path,
    herdr_config: Option<PathBuf>,
) -> App {
    let (palette, theme_warning) = crate::config::view_theme(config);
    let (theme, herdr_warning) = theme.in_palette(palette, herdr_config.as_deref());
    let (layout, layout_warning) = crate::config::view_layout(config);
    let mut app = App::new(options, theme);
    app.herdr_config = herdr_config;
    app.message = match (theme_warning, layout_warning) {
        // An unreadable config is both settings' warning; say it once.
        (Some(read), Some(again)) if read == again => Some(format!(
            "{read}; using {} and {}",
            palette.name(),
            layout.name()
        )),
        (theme_warning, layout_warning) => {
            let warnings: Vec<String> = [
                theme_warning.map(|w| format!("{w}; using {}", palette.name())),
                herdr_warning,
                layout_warning.map(|w| format!("{w}; using {}", layout.name())),
            ]
            .into_iter()
            .flatten()
            .collect();
            (!warnings.is_empty()).then(|| warnings.join("; "))
        }
    };
    app
}

fn save_theme(config: &std::path::Path, palette: Palette) -> Response {
    Response::SavedTheme(crate::config::set(config, "view.theme", palette.name()))
}

pub struct App {
    options: Options,
    theme: Theme,
    /// [`Dirs::herdr_config`].
    herdr_config: Option<PathBuf>,
    /// The first tick, from which the spinner's frame counts.
    opened: Option<Instant>,
    read: Option<Read>,
    mail: Mail,
    /// Every event read so far, by `Event::id`; `None` before the first read.
    seen_events: Option<HashSet<(String, usize, String)>>,
    /// Events that arrived with the last read, shown bold.
    fresh_events: HashSet<(String, usize, String)>,
    outlines: Outlines,
    gates: Gates,
    since: Since,
    unwatched: Unwatched,
    selected: usize,
    /// The selected row's identity, to keep it selected as rows re-sort.
    selected_key: Option<Key>,
    /// Rows the selected agent's details are scrolled down.
    detail_scroll: usize,
    /// How far the last draw could scroll them, and by how much a page is.
    detail_room: Cell<(usize, usize)>,
    message: Option<String>,
    /// When the read in flight was requested.
    reading: Option<Instant>,
    /// When the last read was requested or arrived; `None` before the first.
    polled: Option<Instant>,
    /// An event arrived since the last read was requested.
    invalidated: bool,
    /// herdr's events are subscribed, so the poll slows.
    live: bool,
    /// An `s` is being served, which holds up the reads queued behind it.
    summoning: bool,
    /// A quit pressed while summoning, held until the start settles so a
    /// split it made is either running the shepherd or closed; a second
    /// press quits at once, in case herdr hangs.
    quit_after_summon: bool,
    quit: bool,
    /// [`Dirs::followed`].
    followed: Option<Followed>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Shepherd(String),
    Member(String),
    Stray(String),
}

enum Target<'a> {
    Shepherd(&'a Shepherd),
    Member(&'a Member),
    Stray(&'a Stray),
}

impl Target<'_> {
    fn key(&self) -> Key {
        match self {
            Target::Shepherd(s) => Key::Shepherd(s.name.clone()),
            Target::Member(m) => Key::Member(m.key()),
            Target::Stray(s) => Key::Stray(s.pane.clone()),
        }
    }
}

struct Row {
    line: Line<'static>,
    /// Index among the selectable rows.
    target: Option<usize>,
}

/// A titled box of rows: a herd, `ungrouped`, `retired` or the strays.
struct Panel {
    title: Line<'static>,
    rows: Vec<Row>,
    /// Columns the panel needs to show its title and rows whole.
    width: u16,
    /// Columns that show every column before the branch and the branch's
    /// first [`BRANCH_SHOWN`] characters; the strays' rows whole.
    least: u16,
    /// A herd table, not the strays.
    table: bool,
}

impl Panel {
    fn height(&self) -> u16 {
        (self.rows.len() + 2).min(u16::MAX as usize) as u16
    }
}

/// The selected agent's details, titled with its name.
struct Detail {
    title: String,
    lines: Vec<Line<'static>>,
}

/// A box in the scrolled list column.
enum Stacked {
    Panel(Panel),
    Detail(Detail, u16),
}

impl Stacked {
    fn height(&self) -> u16 {
        match self {
            Stacked::Panel(p) => p.height(),
            Stacked::Detail(_, height) => *height,
        }
    }
}

impl App {
    pub fn new(options: Options, theme: Theme) -> App {
        App {
            options,
            theme,
            herdr_config: None,
            opened: None,
            read: None,
            mail: Mail::default(),
            seen_events: None,
            fresh_events: HashSet::new(),
            outlines: Outlines::default(),
            gates: Gates::default(),
            since: Since::default(),
            unwatched: Unwatched::default(),
            selected: 0,
            selected_key: None,
            detail_scroll: 0,
            detail_room: Cell::default(),
            message: None,
            reading: None,
            polled: None,
            invalidated: false,
            live: false,
            summoning: false,
            quit_after_summon: false,
            quit: false,
            followed: None,
        }
    }

    /// Starts with `note` shown after any message, until the first key.
    pub fn noting(mut self, note: Option<String>) -> App {
        self.message = match (self.message.take(), note) {
            (Some(message), Some(note)) => Some(format!("{message}; {note}")),
            (message, note) => message.or(note),
        };
        self
    }

    /// A read, when one is due and none is in flight.
    pub fn tick(&mut self, now: Instant) -> Option<Request> {
        self.opened.get_or_insert(now);
        self.invalidated |= self.followed.as_ref().is_some_and(Followed::take_unshown);
        let due = self.invalidated
            || self.mail.due.is_some_and(|due| now >= due)
            || self.polled.is_none_or(|at| now >= at + self.poll());
        (due && self.reading.is_none()).then(|| self.request_read(now))
    }

    /// Something herdr shows may have changed: read again as soon as no read
    /// is in flight.
    pub fn invalidate(&mut self) {
        self.invalidated = true;
    }

    pub fn set_live(&mut self, live: bool) {
        self.live = live;
    }

    /// Events cover agent status only when subscribed and the last read could
    /// see herdr's panes to subscribe to. A warning that isn't about herdr
    /// leaves the code at 0.
    fn poll(&self) -> Duration {
        let herdr_read = self.read.as_ref().is_some_and(|r| r.code == 0);
        if self.live && herdr_read {
            SUBSCRIBED_POLL
        } else {
            POLL
        }
    }

    fn request_read(&mut self, now: Instant) -> Request {
        self.reading = Some(now);
        self.invalidated = false;
        self.polled = Some(now);
        Request::Read(self.options)
    }

    pub fn apply(&mut self, response: Response, now: Instant) -> Result<()> {
        match response {
            // Read with options since toggled; the read for the new ones is queued.
            Response::Read(options, _) if options != self.options => {}
            Response::Read(_, result) => {
                self.reading = None;
                self.polled = Some(now);
                let (read, mail, outlines, gates) = *result?;
                let blocker = self.selected_blocker();
                self.since = self.since.observe(&read.view, now);
                self.unwatched = self.unwatched.observe(&read.view, now);
                let events: HashSet<_> = mail
                    .events(&read.view)
                    .into_iter()
                    .map(|e| e.id())
                    .collect();
                let seen = self.seen_events.get_or_insert_with(|| events.clone());
                self.fresh_events = events.difference(seen).cloned().collect();
                seen.extend(events);
                self.read = Some(read);
                self.mail = mail;
                self.outlines = outlines;
                self.gates = gates;
                let kept = self
                    .selected_key
                    .as_ref()
                    .and_then(|key| self.keys_in_order().iter().position(|k| k == key));
                let opened = self.selected_key.is_none();
                let first = opened.then(|| self.first_agent()).flatten();
                self.select(kept.or(first).unwrap_or(self.selected));
                if self.selected_blocker() != blocker {
                    self.detail_scroll = 0;
                }
            }
            Response::Focus(_, Ok(())) => {}
            Response::Focus(pane, Err(e)) => self.message = Some(format!("focus {pane}: {e:#}")),
            Response::SavedTheme(Ok(())) => {}
            Response::SavedTheme(Err(e)) => self.message = Some(format!("save theme: {e:#}")),
            Response::Shepherd(name, result) => {
                self.summoning = false;
                self.quit = self.quit_after_summon;
                let how = match result {
                    Ok(Summoned::Focused(pane)) => format!("live in {pane}"),
                    Ok(Summoned::Started(pane)) => format!("started in {pane}"),
                    Ok(Summoned::Unfocused(pane, e)) => {
                        format!("started in {pane}; focus failed: {e}")
                    }
                    Ok(Summoned::Unprompted(pane, why)) => {
                        format!("started in {pane}, but {why}")
                    }
                    Ok(Summoned::Elsewhere(place)) => format!(
                        "its Claude (pid {}) runs in {} on {}; not starting another",
                        place.process.pid,
                        place.pane,
                        place.socket.display()
                    ),
                    Ok(Summoned::NoPane) => "not live; open the view as a pane to start it".into(),
                    Err(e) => format!("{e:#}"),
                };
                self.message = Some(format!("s: {name}, {how}"));
            }
            Response::SwitchedLayout(result) => {
                self.message = Some(match result {
                    Ok(Switch::Switched(to)) => format!("switched to {}", to.name()),
                    Ok(Switch::Unswitched(why)) => format!("layout unchanged: {why}"),
                    Err(e) => format!("switch layout: {e:#}"),
                })
            }
        }
        Ok(())
    }

    pub fn press(&mut self, key: KeyCode, now: Instant) -> Option<Request> {
        self.message = None;
        match key {
            KeyCode::Char('q') | KeyCode::Esc if self.summoning && !self.quit_after_summon => {
                self.quit_after_summon = true;
                self.message =
                    Some("quitting once the shepherd is up; press again to quit now".into());
            }
            KeyCode::Char('q') | KeyCode::Esc => self.quit = true,
            KeyCode::Char('x') => {
                self.options.strays = !self.options.strays;
                return Some(self.request_read(now));
            }
            KeyCode::Char('a') => {
                self.options.all = !self.options.all;
                return Some(self.request_read(now));
            }
            KeyCode::Char('t') => {
                let next = self.theme.palette().next();
                (self.theme, self.message) =
                    self.theme.in_palette(next, self.herdr_config.as_deref());
                return Some(Request::SaveTheme(self.theme.palette()));
            }
            KeyCode::Char('s') if self.summoning => {}
            KeyCode::Char('s') => {
                self.summoning = true;
                return Some(Request::Shepherd(self.summon()));
            }
            KeyCode::Char('v') => return Some(Request::SwitchLayout),
            KeyCode::Down | KeyCode::Char('j') => self.select(self.selected + 1),
            KeyCode::Up | KeyCode::Char('k') => self.select(self.selected.saturating_sub(1)),
            KeyCode::PageDown | KeyCode::Char('J') => {
                let (most, page) = self.detail_room.get();
                self.detail_scroll = (self.detail_scroll + page).min(most);
            }
            KeyCode::PageUp | KeyCode::Char('K') => {
                let (most, page) = self.detail_room.get();
                self.detail_scroll = self.detail_scroll.min(most).saturating_sub(page);
            }
            KeyCode::Enter => return self.focus(),
            _ => {}
        }
        None
    }

    pub fn quit(&self) -> bool {
        self.quit
    }

    pub fn draw(&self, frame: &mut Frame, now: Instant) {
        let window = self.block().title(self.theme.wordmark(" loopherd "));
        let inner = window.inner(frame.area());
        frame.render_widget(window, frame.area());
        let notes: Vec<Vec<Line>> = self
            .notes(now)
            .iter()
            .map(|n| wrapped(n, inner.width.saturating_sub(1)))
            .collect();
        let ticker_height = match frame.area().height >= TICKER_MIN_HEIGHT {
            true => 4,
            false => 0,
        };
        // Notes keep half the space at most, and the newest whole notes when cut.
        let room = inner.height.saturating_sub(2 + ticker_height) / 2;
        let notes = newest_whole(notes, room as usize);
        let notes_height = notes.len();
        let [banner, body, notes_area, ticker_area, footer] = Layout::vertical([
            Constraint::Length(1),
            Constraint::Min(0),
            Constraint::Length(notes_height as u16),
            Constraint::Length(ticker_height),
            Constraint::Length(1),
        ])
        .areas(inner);
        frame.render_widget(self.banner(banner.width), banner);
        let room = body.width.saturating_sub(DETAIL_BESIDE_MIN_WIDTH);
        let least = |panels: &[Panel]| panels.iter().map(|p| p.least).max().unwrap_or(0);
        let mut panels = self.panels(now, true);
        // A reviewer starting shouldn't push the detail under the list.
        if least(&panels) > room {
            let unmarked = self.panels(now, false);
            if least(&unmarked) <= room {
                panels = unmarked;
            }
        }
        let tables = panels.iter().map(|p| p.width).max().unwrap_or(0);
        let least = least(&panels);
        self.detail_room.take();
        match self.detail(now) {
            Some(detail) if panels.iter().any(|p| p.table) && least <= room => {
                let [list, side] =
                    Layout::horizontal([Constraint::Length(tables.min(room)), Constraint::Fill(1)])
                        .areas(body);
                self.draw_panels(frame.buffer_mut(), list, panels, None);
                self.draw_detail(frame.buffer_mut(), side, detail);
            }
            detail => self.draw_panels(frame.buffer_mut(), body, panels, detail),
        }
        frame.render_widget(Paragraph::new(notes), notes_area);
        if ticker_height > 0 {
            self.draw_ticker(frame.buffer_mut(), ticker_area);
        }
        frame.render_widget(self.keys(), footer);
    }

    /// The two newest events in a dim box.
    fn draw_ticker(&self, out: &mut Buffer, area: Rect) {
        let block = Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(Modifier::DIM);
        let inner = block.inner(area);
        block.render(area, out);
        let text = Rect {
            x: inner.x + 1,
            width: inner.width.saturating_sub(2),
            ..inner
        };
        let Some(read) = &self.read else {
            return;
        };
        let lines: Vec<Line> = self
            .mail
            .events(&read.view)
            .into_iter()
            .take(2)
            .map(|e| {
                let fresh = self.fresh_events.contains(&e.id());
                ticker::line(&e.shown, e.entry, fresh, text.width, self.theme)
            })
            .collect();
        Paragraph::new(lines).render(text, out);
    }

    /// What waits on the human, naming as many as fit in `width`.
    fn banner(&self, width: u16) -> Line<'static> {
        let Some(read) = &self.read else {
            return Line::default();
        };
        let Waiting {
            questions,
            blocked,
            items,
        } = waiting(&read.view);
        // Without herdr's agents every status is unknown, blocked included.
        let statuses_read = read.code == 0;
        if items.is_empty() && statuses_read {
            return Line::styled(" nothing waiting on you", Modifier::DIM);
        }
        let blocked = match statuses_read {
            true => blocked.to_string(),
            false => "?".into(),
        };
        let plural = if questions == 1 { "" } else { "s" };
        let mut text = format!(" ⚑ {questions} question{plural} · {blocked} blocked");
        let width = width as usize;
        let columns = |s: &str| Span::raw(s).width();
        for (i, item) in items.iter().enumerate() {
            let separator = if i == 0 { " — " } else { ", " };
            let ellipsis = if i + 1 < items.len() {
                columns(" …")
            } else {
                0
            };
            let wanted = [&text, separator, item].map(columns);
            if wanted.iter().sum::<usize>() + ellipsis > width {
                text.push_str(" …");
                break;
            }
            text.push_str(separator);
            text.push_str(item);
        }
        Line::styled(text, self.theme.title())
    }

    fn block(&self) -> Block<'static> {
        Block::bordered()
            .border_type(BorderType::Rounded)
            .border_style(self.theme.border())
    }

    /// The panels stacked top to bottom and scrolled to keep the selected row
    /// in view, with `detail` under the panel holding it and kept in view
    /// below it where the height allows. Panels below the view aren't drawn.
    fn draw_panels(
        &self,
        out: &mut Buffer,
        body: Rect,
        panels: Vec<Panel>,
        detail: Option<Detail>,
    ) {
        let holds_selected = |panel: &Panel| {
            panel
                .rows
                .iter()
                .position(|r| r.target == Some(self.selected))
        };
        let holder = panels.iter().position(|p| holds_selected(p).is_some());
        let mut detail = detail.filter(|_| holder.is_some()).map(|d| {
            let text_width = body.width.saturating_sub(4);
            let rows = detail::fit(d.lines.clone(), text_width, u16::MAX).len();
            let height = (rows + 2).min(u16::MAX as usize) as u16;
            Stacked::Detail(d, height)
        });
        let mut stack = vec![];
        for (i, panel) in panels.into_iter().enumerate() {
            stack.push(Stacked::Panel(panel));
            if Some(i) == holder {
                stack.extend(detail.take());
            }
        }
        let mut top = 0u16;
        let mut selected_line = 0;
        let mut detail_top = 0;
        let mut detail_bottom = 0;
        for item in &stack {
            match item {
                Stacked::Panel(panel) => {
                    if let Some(i) = holds_selected(panel) {
                        selected_line = top.saturating_add(1 + i as u16);
                    }
                }
                Stacked::Detail(..) => {
                    detail_top = top;
                    detail_bottom = top.saturating_add(item.height());
                }
            }
            top = top.saturating_add(item.height());
        }
        let at_rest = self.at_rest();
        let line_row = at_rest.is_some() && body.height >= AT_REST_LINE_MIN_HEIGHT;
        let view = Rect {
            height: body.height - u16::from(line_row),
            ..body
        };
        let whole_detail = detail_bottom;
        // A detail whose first text line no scroll could show mustn't push the herd's title off.
        let detail_bottom =
            match detail_top.saturating_add(1) < selected_line.saturating_add(view.height) {
                true => detail_bottom,
                false => 0,
            };
        let scroll = (selected_line + 1)
            .max(detail_bottom)
            .saturating_sub(view.height)
            .min(selected_line);
        let hidden = whole_detail.saturating_sub(scroll.saturating_add(view.height));
        if hidden > 0 {
            let page = usize::from(view.height).saturating_sub(1).max(1);
            self.detail_room.set((hidden.into(), page));
        }
        let scroll = scroll + hidden.min(self.detail_scroll.min(u16::MAX.into()) as u16);
        let bottom = scroll.saturating_add(view.height);
        let shown: Vec<Stacked> = stack
            .into_iter()
            .scan(0u16, |top, item| {
                let starts = *top;
                *top = top.saturating_add(item.height());
                (starts < bottom).then_some(item)
            })
            .collect();
        let height = shown.iter().fold(0u16, |h, p| h.saturating_add(p.height()));
        // Drawn whole off-screen, so a box cut by the view keeps its borders.
        let mut page = Buffer::empty(Rect::new(0, 0, body.width, height));
        let mut y = 0;
        for item in shown {
            let area = Rect::new(0, y, body.width, item.height()).intersection(page.area);
            y = y.saturating_add(item.height());
            let panel = match item {
                Stacked::Panel(panel) => panel,
                Stacked::Detail(detail, _) => {
                    self.draw_detail(&mut page, area, detail);
                    continue;
                }
            };
            let block = self.block().title(panel.title);
            let inner = block.inner(area);
            block.render(area, &mut page);
            for (row, y) in panel.rows.into_iter().zip(inner.y..inner.bottom()) {
                let line = match row.target == Some(self.selected) {
                    true => highlighted(row.line, inner.width, self.theme.selected()),
                    false => row.line,
                };
                line.render(
                    Rect {
                        y,
                        height: 1,
                        ..inner
                    },
                    &mut page,
                );
            }
        }
        for y in 0..height.saturating_sub(scroll).min(view.height) {
            for x in 0..body.width {
                out[(body.x + x, body.y + y)] = page[(x, scroll + y)].clone();
            }
        }
        if let Some(line) = at_rest {
            let used = height.min(view.height);
            let below = Rect {
                y: body.y + used,
                height: body.height - used,
                ..body
            };
            // The sheep, a blank and the line, else the line alone.
            let fits = below.height >= SHEEP.len() as u16 + 2;
            let sheep = fits && body.height >= QUIET_SHEEP_MIN_HEIGHT;
            self.draw_quiet(out, below, line, sheep);
        }
    }

    /// The line under the sheep when nothing is at work: the view shows no
    /// agent, or only idle leads of herds that are all paused and retired members.
    fn at_rest(&self) -> Option<&'static str> {
        let read = self.read.as_ref()?;
        let mut targets = self.targets();
        targets.retain(|t| !matches!(t, Target::Shepherd(_)));
        if targets.is_empty() {
            return Some("the herd is quiet");
        }
        targets.retain(|t| !matches!(t, Target::Member(m) if m.retired.is_some()));
        let idle_lead = |t: &Target| {
            matches!(t, Target::Member(m)
                if m.lead
                    && matches!(m.status, AgentStatus::Idle | AgentStatus::Done)
                    && !m.blocked_on_question())
        };
        let mut open_herds = read.view.herds.iter().filter(|h| !h.members.is_empty());
        let paused = open_herds.all(|h| h.paused.is_some());
        let only_idle_leads = !targets.is_empty() && targets.iter().all(idle_lead);
        (paused && only_idle_leads).then_some("the herd is paused")
    }

    /// A grazing sheep from the install splash over `line`, centered in `area`.
    fn draw_quiet(&self, out: &mut Buffer, area: Rect, line: &'static str, sheep: bool) {
        let mut lines: Vec<Line> = vec![];
        if sheep {
            let width = SHEEP.iter().map(|r| r.chars().count()).max().unwrap_or(0);
            lines.extend(
                SHEEP
                    .iter()
                    .map(|r| Line::styled(format!("{r:<width$}"), self.theme.sheep())),
            );
            lines.push(Line::default());
        }
        lines.push(Line::styled(line, self.theme.label()));
        let [area] = Layout::vertical([Constraint::Length(lines.len() as u16)])
            .flex(Flex::Center)
            .areas(area);
        Paragraph::new(lines).centered().render(area, out);
    }

    fn detail(&self, now: Instant) -> Option<Detail> {
        Some(match self.targets().get(self.selected)? {
            Target::Shepherd(s) => Detail {
                title: s.name.clone(),
                lines: detail::shepherd(
                    s,
                    &self.shepherd_status(s),
                    &time(self.since.of_shepherd(s, now)),
                ),
            },
            Target::Member(m) => {
                let time = time(self.since.of(&m.key(), now));
                Detail {
                    title: m.name.clone(),
                    lines: detail::member(m, &self.mail, &self.gates, &time, self.theme),
                }
            }
            Target::Stray(s) => Detail {
                title: "stray".into(),
                lines: detail::stray(s),
            },
        })
    }

    /// The selected agent's details in a box titled with its name.
    fn draw_detail(&self, out: &mut Buffer, area: Rect, Detail { title, lines }: Detail) {
        let block = self
            .block()
            .title(Span::styled(format!(" {title} "), self.theme.title()));
        let inner = block.inner(area);
        block.render(area, out);
        let text = Rect {
            x: inner.x + 1,
            width: inner.width.saturating_sub(2),
            ..inner
        };
        let mut rows = detail::wrapped(lines, text.width);
        let hidden = rows.len().saturating_sub(text.height.into());
        // A detail in the list is drawn whole, and the list scrolls it.
        if hidden > 0 {
            let page = usize::from(text.height).saturating_sub(1).max(1);
            self.detail_room.set((hidden, page));
            rows.drain(..self.detail_scroll.min(hidden));
        }
        Paragraph::new(detail::cut(rows, text.width, text.height)).render(text, out);
    }

    fn keys(&self) -> Line<'static> {
        let t = self.theme;
        let mut spans = vec![];
        let key = |spans: &mut Vec<Span<'static>>, key: &'static str, label: &'static str| {
            spans.push(Span::raw(if spans.is_empty() { " " } else { "  " }));
            spans.push(Span::styled(key, t.key()));
            spans.push(Span::styled(format!(" {label}"), t.label()));
        };
        key(&mut spans, "q", "quit");
        key(&mut spans, "↑↓/jk", "select");
        key(&mut spans, "enter", "focus");
        if self.detail_room.get().0 > 0 {
            key(&mut spans, "J/K", "scroll");
        }
        key(&mut spans, "t", "theme");
        for (k, label, on) in [
            ("x", "strays:", self.options.strays),
            ("a", "all:", self.options.all),
        ] {
            key(&mut spans, k, label);
            spans.push(Span::raw(" "));
            spans.push(Span::styled(if on { "on" } else { "off" }, t.toggle(on)));
        }
        // Last, so a narrow view cuts them before the toggles' state.
        key(&mut spans, "v", "layout");
        key(&mut spans, "s", "shepherd");
        Line::from(spans)
    }

    fn select(&mut self, index: usize) {
        let keys = self.keys_in_order();
        self.selected = index.min(keys.len().saturating_sub(1));
        let key = keys.into_iter().nth(self.selected);
        if key != self.selected_key {
            self.detail_scroll = 0;
        }
        self.selected_key = key;
    }

    fn selected_blocker(&self) -> detail::Blocker {
        match self.targets().get(self.selected) {
            Some(Target::Member(member)) => detail::blocker(member, &self.mail),
            _ => detail::Blocker::default(),
        }
    }

    fn keys_in_order(&self) -> Vec<Key> {
        self.targets().iter().map(Target::key).collect()
    }

    /// The first member or stray, which the view opens on: the human's next
    /// step is there more often than on a shepherd's row.
    fn first_agent(&self) -> Option<usize> {
        let targets = self.targets();
        targets
            .iter()
            .position(|t| !matches!(t, Target::Shepherd(_)))
    }

    fn summon(&self) -> Summon {
        match &self.selected_key {
            Some(Key::Shepherd(name)) => Summon::Named(name.clone()),
            _ => Summon::Over(self.selected_herd()),
        }
    }

    /// A shepherd's STATUS cell.
    fn shepherd_status(&self, shepherd: &Shepherd) -> String {
        let status = crate::shepherds::label(shepherd);
        match self.unwatched.warns(shepherd) {
            true => format!("{status}, no watch"),
            false => status.into(),
        }
    }

    /// The herd whose section holds the selected row.
    fn selected_herd(&self) -> Option<String> {
        let Some(Key::Member(key)) = &self.selected_key else {
            return None;
        };
        let read = self.read.as_ref()?;
        let herd = read
            .view
            .herds
            .iter()
            .find(|h| h.members.iter().any(|m| m.key() == *key))?;
        Some(herd.name.clone())
    }

    /// The tag of `member`'s herd, when this machine follows it.
    fn followed_as(&self, member: &Member) -> Option<&Tag> {
        let herds = self.read.iter().flat_map(|read| &read.view.herds);
        let mut followed = herds.filter_map(|h| Some((h, h.sharing.as_ref()?)));
        let (_, tag) = followed.find(|(herd, tag)| {
            tag.is_followed() && herd.members.iter().any(|m| std::ptr::eq(m, member))
        })?;
        Some(tag)
    }

    /// A focus request for the selected agent, or the reason there's none.
    fn focus(&mut self) -> Option<Request> {
        let targets = self.targets();
        let refusal = match targets.get(self.selected)? {
            Target::Shepherd(s) => match &s.state {
                ShepherdState::Live { pane, .. } => return Some(Request::Focus(pane.clone())),
                ShepherdState::Elsewhere { .. } => format!(
                    "{} runs in {}, outside this herdr",
                    s.name,
                    crate::shepherds::place(s)
                ),
                ShepherdState::NotLive => {
                    format!("{} isn't live; press s to start it", s.name)
                }
                ShepherdState::Unknown => format!(
                    "can't tell whether {} is live; press s to focus or start it",
                    s.name
                ),
            },
            Target::Member(m) if let Some(tag) = self.followed_as(m) => format!(
                "{}'s herd is {}, so this view only shows it",
                m.name,
                tag.text()
            ),
            Target::Member(m) if m.gone => {
                format!("{} is gone; `loopherd revive` can bring it back", m.name)
            }
            // Only a live agent has a tab.
            Target::Member(m) if m.tab.is_none() => {
                format!("{} has no live pane to focus", m.name)
            }
            Target::Member(m) => return Some(Request::Focus(m.pane.clone())),
            Target::Stray(s) => return Some(Request::Focus(s.pane.clone())),
        };
        self.message = Some(refusal);
        None
    }

    /// The live panes the view shows, whose status changes it must see.
    pub fn panes(&self) -> Vec<String> {
        self.targets()
            .into_iter()
            .filter_map(|t| match t {
                Target::Shepherd(s) => s.pane().map(str::to_string),
                // Its pane is another herdr's, or read-only here.
                Target::Member(m) if self.followed_as(m).is_some() => None,
                Target::Member(m) => m.tab.as_ref().map(|_| m.pane.clone()),
                Target::Stray(s) => Some(s.pane.clone()),
            })
            .collect()
    }

    /// The shepherds, members in display order, then listed strays.
    fn targets(&self) -> Vec<Target<'_>> {
        let Some(read) = &self.read else {
            return vec![];
        };
        let shepherds = read.view.shepherds.iter().map(Target::Shepherd);
        let members = sections(&read.view)
            .into_iter()
            .flat_map(|(_, members)| members)
            .map(Target::Member);
        let strays = read.view.strays.agents.iter().flatten().map(Target::Stray);
        shepherds.chain(members).chain(strays).collect()
    }

    /// Lines under the panels: the gone legend, mail, outline and herdr problems,
    /// that the first read is pending or herdr is slow, and what the last key did.
    fn notes(&self, now: Instant) -> Vec<String> {
        let mut notes = vec![];
        if let Some(read) = &self.read {
            let sections = sections(&read.view);
            let shown = || sections.iter().flat_map(|(_, m)| m.iter());
            if shown().any(|m| m.gone) {
                notes.push(crate::status::GONE_LEGEND.into());
            }
            if shown().any(|m| m.session_mismatch) {
                notes.push(crate::status::SESSION_MISMATCH_LEGEND.into());
            }
            // Before herdr's problem, since the notes keep the newest when cut.
            notes.extend(self.mail.warnings.iter().cloned());
            notes.extend(self.outlines.problems());
            notes.extend(
                read.problem
                    .iter()
                    .flat_map(|p| p.lines())
                    .map(String::from),
            );
        }
        match (&self.read, self.reading) {
            (_, _) if self.summoning => notes.push("bringing up the shepherd…".into()),
            (None, _) => notes.push("reading herdr and the ledger…".into()),
            (Some(_), Some(since)) if now.saturating_duration_since(since) >= POLL => {
                let waited = now.saturating_duration_since(since).as_secs();
                notes.push(format!(
                    "herdr hasn't answered for {waited}s; showing the last read"
                ));
            }
            _ => {}
        }
        notes.extend(self.message.clone());
        notes
    }

    /// The shepherds' rows, above the herds; `None` with no herd files.
    fn shepherds_panel(&self, now: Instant) -> Option<Panel> {
        let shepherds = &self.read.as_ref()?.view.shepherds;
        let cells: Vec<Vec<String>> = shepherds
            .iter()
            .map(|s| {
                vec![
                    s.name.clone(),
                    self.shepherd_status(s),
                    time(self.since.of_shepherd(s, now)),
                    crate::shepherds::herd_count(s),
                    crate::shepherds::place(s),
                ]
            })
            .collect();
        let mut widths = widths(&cells);
        let time_width = widths.get_mut(2)?;
        *time_width = (*time_width).max(TIME_WIDTH);
        let rows: Vec<Row> = cells
            .iter()
            .enumerate()
            .map(|(target, cells)| Row {
                line: Line::raw(format!(" {}", aligned(cells, &widths))),
                target: Some(target),
            })
            .collect();
        let title = Line::styled(" shepherds ", Modifier::BOLD);
        let widest = rows.iter().map(|r| r.line.width()).max().unwrap_or(0);
        let width = (widest.max(title.width()) + 2).min(u16::MAX as usize) as u16;
        Some(Panel {
            title,
            rows,
            width,
            least: width,
            table: false,
        })
    }

    /// The shepherds, herd tables and strays; `marked` adds [`REVIEWER_RUNNING`] to
    /// each STATUS a lead's reviewer checks.
    fn panels(&self, now: Instant, marked: bool) -> Vec<Panel> {
        let Some(read) = &self.read else {
            return vec![];
        };
        let view = &read.view;
        let sections = sections(view);
        let gauges: Vec<Vec<Option<Span>>> = sections
            .iter()
            .map(|(_, members)| {
                members
                    .iter()
                    .map(|m| {
                        let (context, limit) = self.mail.context_use(&m.key())?;
                        Some(self.theme.gauge(context, limit))
                    })
                    .collect()
            })
            .collect();
        let gauged = gauges.iter().flatten().any(Option::is_some);
        let reviews: Vec<Reviews> = sections
            .iter()
            .map(|(_, members)| reviews(members, &self.mail))
            .collect();
        let cells: Vec<Vec<Vec<String>>> = sections
            .iter()
            .zip(&gauges)
            .zip(&reviews)
            .map(|(((_, members), gauges), reviews)| {
                members
                    .iter()
                    .zip(gauges)
                    .map(|(m, gauge)| {
                        let mut cells = row(m);
                        // The worktree: the detail pane shows its whole path.
                        cells.remove(3);
                        if let Some(gate) = self.gates.status(m) {
                            cells[1] = format!("{} · {gate}", cells[1]);
                        }
                        if marked && reviews.values().any(|name| *name == m.name) {
                            cells[1].push_str(REVIEWER_RUNNING);
                        }
                        let pr = self.mail.pr(m);
                        cells.insert(
                            2,
                            pr.map(|pr| format!("#{}", pr.number)).unwrap_or_default(),
                        );
                        cells.insert(2, time(self.since.of(&m.key(), now)));
                        if gauged {
                            let gauge = gauge.as_ref().map(|g| g.content.to_string());
                            cells.insert(GAUGE, gauge.unwrap_or_default());
                        }
                        cells
                    })
                    .collect()
            })
            .collect();
        let mut headings: Vec<String> = HEADINGS.map(String::from).to_vec();
        if gauged {
            headings.insert(GAUGE, "CONTEXT".into());
        }
        let retired = |members: &[Member]| members.iter().any(|m| m.retired.is_some());
        let column_widths = |cells: Vec<Vec<String>>| {
            let mut widths = widths(cells.iter().chain([&headings]));
            if let Some(w) = widths.get_mut(2) {
                *w = (*w).max(TIME_WIDTH);
            }
            let heading = Line::from(vec![
                Span::raw("   "),
                Span::styled(aligned(&headings, &widths), self.theme.heading()),
            ]);
            (widths, heading)
        };
        // A retired row's long status cell widens only the retired panel.
        let open = column_widths(
            sections
                .iter()
                .zip(&cells)
                .flat_map(|((_, members), cells)| members.iter().zip(cells))
                .map(|(member, cells)| {
                    let mut cells = cells.clone();
                    if member.retired.is_some() {
                        cells[1].clear();
                    }
                    cells
                })
                .collect(),
        );
        let all = column_widths(cells.iter().flatten().cloned().collect());
        let spinner = self.opened.map_or(0, |at| {
            now.saturating_duration_since(at).as_millis() / TICK.as_millis()
        }) as usize;
        let branch = if gauged { GAUGE + 2 } else { GAUGE + 1 };
        let mut panels: Vec<Panel> = self.shepherds_panel(now).into_iter().collect();
        let mut target = view.shepherds.len();
        for (i, ((((name, members), cells), gauges), reviews)) in sections
            .iter()
            .zip(&cells)
            .zip(gauges)
            .zip(&reviews)
            .enumerate()
        {
            let (widths, heading) = match retired(members) {
                true => &all,
                false => &open,
            };
            let mut rows = vec![];
            if !members.is_empty() {
                rows.push(Row {
                    line: heading.clone(),
                    target: None,
                });
            }
            for ((member, cells), gauge) in members.iter().zip(cells).zip(gauges) {
                let (glyph, style) = self.theme.glyph(member, spinner);
                let mut spans = vec![Span::raw(" "), Span::styled(glyph, style), Span::raw(" ")];
                let (text_style, time_style) = match member.gone {
                    true => (
                        Style::new().add_modifier(Modifier::DIM),
                        Modifier::DIM.into(),
                    ),
                    false => {
                        let time = self.since.of(&member.key(), now);
                        let time_style = match time.map(|t| staleness(member, t)) {
                            Some(Staleness::Stale) => self.theme.stale(),
                            Some(Staleness::Overdue) => self.theme.overdue(),
                            _ => Style::new(),
                        };
                        (Style::new(), time_style)
                    }
                };
                let (before, after) = cells.split_at(2);
                spans.extend([
                    Span::styled(format!("{}  ", padded(before, widths)), text_style),
                    Span::styled(format!("{:w$}", after[0], w = widths[2]), time_style),
                ]);
                let rest = match gauged {
                    true => {
                        let cell = format!("{:w$}", after[1], w = widths[GAUGE]);
                        let gauge_style = gauge.map_or(text_style, |g| g.style.patch(text_style));
                        spans.extend([
                            Span::styled("  ", text_style),
                            Span::styled(cell, gauge_style),
                        ]);
                        GAUGE + 1
                    }
                    false => GAUGE,
                };
                spans.push(Span::styled(
                    format!("  {}", aligned(&cells[rest..], &widths[rest..])),
                    text_style,
                ));
                rows.push(Row {
                    line: Line::from(spans),
                    target: Some(target),
                });
                target += 1;
                rows.extend(member.subagents.iter().map(|subagent| Row {
                    line: Line::styled(
                        subagent_row(subagent, reviews.get(subagent.id.as_str()).copied()),
                        Modifier::DIM,
                    ),
                    target: None,
                }));
            }
            // Subagent rows are free text, so only the heading and members set it.
            let widest = rows
                .iter()
                .filter(|r| r.target.is_some())
                .chain(rows.first())
                .map(|r| r.line.width())
                .max()
                .unwrap_or(0);
            let title = match view.herds.get(i) {
                Some(herd) => {
                    let waiting = self.gates.waited_on(herd);
                    self.outlines.title(herd, waiting, self.theme)
                }
                None => Line::styled(format!(" {name} "), Modifier::BOLD),
            };
            let width = (widest.max(title.width()) + 2).min(u16::MAX as usize) as u16;
            let glyph_and_borders = 3 + 2;
            let before_branch: usize = widths[..branch].iter().map(|w| w + 2).sum();
            let least = glyph_and_borders + before_branch + widths[branch].min(BRANCH_SHOWN);
            panels.push(Panel {
                title,
                rows,
                width,
                least: width.min(least.min(u16::MAX as usize) as u16),
                table: true,
            });
        }
        let strays = stray_lines(view);
        let mut strays = strays.lines();
        if let Some(title) = strays.next() {
            let title = Line::styled(format!(" {title} "), Modifier::BOLD);
            let rows: Vec<Row> = strays
                .zip(target..)
                .map(|(line, target)| Row {
                    line: Line::raw(format!(" {}", line.trim_start())),
                    target: Some(target),
                })
                .collect();
            let widest = rows.iter().map(|r| r.line.width() + 2).max().unwrap_or(0);
            let width = widest.max(title.width() + 2).min(u16::MAX as usize) as u16;
            panels.push(Panel {
                title,
                rows,
                width,
                least: widest.min(u16::MAX as usize) as u16,
                table: false,
            });
        }
        panels
    }
}

/// The newest whole notes that fit in `room` lines, oldest dropped first. When
/// not even the newest fits, its opening lines, so no note shows from mid-text.
fn newest_whole(notes: Vec<Vec<Line<'static>>>, room: usize) -> Vec<Line<'static>> {
    let mut kept: Vec<Vec<Line>> = vec![];
    let mut used = 0;
    for note in notes.into_iter().rev() {
        if used + note.len() > room {
            if kept.is_empty() {
                kept.push(note.into_iter().take(room).collect());
            }
            break;
        }
        used += note.len();
        kept.push(note);
    }
    kept.into_iter().rev().flatten().collect()
}

/// `note` indented one column and broken into lines of `width` columns.
fn wrapped(note: &str, width: u16) -> Vec<Line<'static>> {
    let width = (width as usize).max(1);
    let mut lines = vec![];
    let (mut line, mut used) = (String::new(), 0);
    for c in note.chars() {
        let w = Span::raw(c.to_string()).width();
        if used + w > width && !line.is_empty() {
            lines.push(Line::raw(format!(" {}", std::mem::take(&mut line))));
            used = 0;
        }
        line.push(c);
        used += w;
    }
    lines.push(Line::raw(format!(" {line}")));
    lines
}

/// `line` in the selection's style, padded to fill `width`.
fn highlighted(line: Line<'static>, width: u16, style: Style) -> Line<'static> {
    let pad = (width as usize).saturating_sub(line.width());
    let mut spans: Vec<Span> = line
        .spans
        .into_iter()
        .map(|s| s.patch_style(style))
        .collect();
    spans.push(Span::styled(" ".repeat(pad), style));
    Line::from(spans)
}

/// `cells` each padded to its width, without trimming the last.
fn padded(cells: &[String], widths: &[usize]) -> String {
    let cells: Vec<String> = cells
        .iter()
        .zip(widths)
        .map(|(cell, w)| format!("{cell:w$}"))
        .collect();
    cells.join("  ")
}

/// The member each lead subagent reviews, by the subagent's id.
type Reviews<'a> = BTreeMap<&'a str, &'a str>;

/// The lead subagents among `members` whose description names a member's
/// PR as `PR <n>` or `PR #<n>`. A PR two members share names neither.
fn reviews<'a>(members: &'a [Member], mail: &Mail) -> Reviews<'a> {
    let mut prs: BTreeMap<u64, Option<&str>> = BTreeMap::new();
    for m in members {
        if let Some(pr) = mail.pr(m) {
            prs.entry(pr.number)
                .and_modify(|shared| *shared = None)
                .or_insert(Some(m.name.as_str()));
        }
    }
    members
        .iter()
        .filter(|m| m.lead)
        .flat_map(|lead| &lead.subagents)
        .filter_map(|subagent| {
            let number = crate::github::named_pr(subagent.description.as_deref()?)?;
            Some((subagent.id.as_str(), (*prs.get(&number)?)?))
        })
        .collect()
}

/// `   ↳ reviewer  Review PR 325  4m`, under its member's name.
fn subagent_row(subagent: &RunningSubagent, reviewing: Option<&str>) -> String {
    let mut cells = vec![format!("   ↳ {}", subagent.agent_type)];
    let description = subagent.description.clone();
    cells.extend(match reviewing {
        Some(member) => description.map(|d| format!("{d} → {member}")),
        None => description,
    });
    cells.push(age(subagent.age));
    cells.join("  ")
}

/// `3m`, in the largest whole unit.
fn age(d: Duration) -> String {
    match d.as_secs() {
        s if s < 60 => format!("{s}s"),
        s if s < 3600 => format!("{}m", s / 60),
        s => format!("{}h", s / 3600),
    }
}

/// `for 3m`, in the largest whole unit; blank when no change was seen.
fn time(since: Option<Duration>) -> String {
    let Some(d) = since else {
        return String::new();
    };
    format!("for {}", age(d))
}

static STOP_SIGNAL: AtomicI32 = AtomicI32::new(0);

#[cfg(unix)]
extern "C" fn on_stop_signal(signal: libc::c_int) {
    STOP_SIGNAL.store(signal, Ordering::Relaxed);
}

/// No-op on Windows, which has no SIGTERM or SIGHUP.
#[cfg(windows)]
fn catch_stop_signals() -> Result<()> {
    Ok(())
}

/// SIGTERM and SIGHUP set [`STOP_SIGNAL`] so the loop can restore the terminal.
#[cfg(unix)]
fn catch_stop_signals() -> Result<()> {
    for signal in [libc::SIGTERM, libc::SIGHUP] {
        // SAFETY: a zeroed sigaction is valid, and the handler only stores an atomic.
        let failed = unsafe {
            let mut action: libc::sigaction = std::mem::zeroed();
            action.sa_sigaction = on_stop_signal as *const () as libc::sighandler_t;
            libc::sigemptyset(&mut action.sa_mask);
            libc::sigaction(signal, &action, std::ptr::null_mut()) != 0
        };
        if failed {
            anyhow::bail!("catch signal {signal}: {}", std::io::Error::last_os_error());
        }
    }
    Ok(())
}

/// The terminal [`exit_on_hangup`] watches. Its fd stays open for the life of
/// the process.
#[cfg(unix)]
struct WatchedTty(std::os::fd::RawFd);

/// Windows hangs up no terminal, so there is nothing to watch.
#[cfg(windows)]
struct WatchedTty;

#[cfg(windows)]
impl WatchedTty {
    fn await_hangup(&self, _stop: &AtomicI32) {}
}

#[cfg(windows)]
fn exit_on_hangup() -> Result<WatchedTty> {
    Ok(WatchedTty)
}

/// How long an error waits for the hangup that may have caused it.
#[cfg(unix)]
const HANGUP_GRACE: Duration = Duration::from_millis(500);

#[cfg(unix)]
impl WatchedTty {
    /// Sets `stop` to SIGHUP if the terminal hangs up within [`HANGUP_GRACE`],
    /// returning early if a stop signal lands first.
    fn await_hangup(&self, stop: &AtomicI32) {
        let deadline = Instant::now() + HANGUP_GRACE;
        while stop.load(Ordering::Relaxed) == 0 {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            if hung_up(self.0, left) {
                stop.store(libc::SIGHUP, Ordering::Relaxed);
                return;
            }
            // macOS can wake on unread input.
            std::thread::sleep(left.min(Duration::from_millis(10)));
        }
    }
}

/// Whether `fd` reports a hangup within `timeout`; a signal ends the wait early.
#[cfg(unix)]
fn hung_up(fd: std::os::fd::RawFd, timeout: Duration) -> bool {
    // macOS watches only the bits in `events`; Linux ignores POLLHUP there
    // and reports it regardless.
    let mut pollfd = libc::pollfd {
        fd,
        events: libc::POLLHUP,
        revents: 0,
    };
    let timeout = libc::c_int::try_from(timeout.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: pollfd is a valid, live pollfd for the duration of the call.
    let ready = unsafe { libc::poll(&mut pollfd, 1, timeout) };
    ready > 0 && pollfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Exits the process 128 + SIGHUP once the terminal hangs up. crossterm's
/// reader spins on a hung-up tty and never returns to the loop, and a dead
/// terminal has nothing to restore.
#[cfg(unix)]
fn exit_on_hangup() -> Result<WatchedTty> {
    use std::io::IsTerminal;
    use std::os::fd::AsRawFd;

    let tty = if std::io::stdin().is_terminal() {
        None
    } else {
        Some(std::fs::File::open("/dev/tty")?)
    };
    let fd = tty
        .as_ref()
        .map_or(std::io::stdin().as_raw_fd(), |f| f.as_raw_fd());
    std::thread::spawn(move || {
        let _tty = tty;
        while !hung_up(fd, Duration::MAX) {
            // macOS can wake on unread input; crossterm drains it meanwhile.
            std::thread::sleep(TICK);
        }
        // SAFETY: _exit takes no pointers.
        unsafe { libc::_exit(128 + libc::SIGHUP) };
    });
    Ok(WatchedTty(fd))
}

/// Runs the TUI until `q`, Ctrl+C, SIGTERM or SIGHUP, reading again on each
/// herdr event and polling as a fallback. Exits 128 + the signal's number when
/// a signal stopped it, and 128 + SIGHUP when the terminal hangs up.
pub fn run<H, S, A>(
    herdr: H,
    subscriber: S,
    authority: A,
    dirs: Dirs,
    options: Options,
    theme: Theme,
    note: Option<String>,
) -> Result<i32>
where
    H: Herdr + Send + 'static,
    S: Subscriber + 'static,
    A: Authority + Send + 'static,
{
    catch_stop_signals()?;
    let tty = exit_on_hangup()?;
    let config = dirs.config.clone();
    let herdr_config = dirs.herdr_config.clone();
    let followed = dirs.followed.clone();
    let reader = spawn_reader(herdr, authority, dirs);
    let watch = watch(subscriber);
    let mut terminal = ratatui::try_init()?;
    release_mouse_on_panic();
    let result = execute!(std::io::stdout(), EnableMouseCapture)
        .map_err(anyhow::Error::from)
        .and_then(|()| {
            run_loop(
                &mut terminal,
                App {
                    followed,
                    ..opening(options, theme, &config, herdr_config).noting(note)
                },
                &reader,
                &watch,
                terminal_event,
                &STOP_SIGNAL,
                &config,
            )
        });
    let restored = execute!(std::io::stdout(), DisableMouseCapture).and(ratatui::try_restore());
    // A hung read keeps the reader thread blocked; exiting the process ends it.
    settle(result, restored, &STOP_SIGNAL, &tty)
}

/// Puts mouse capture's release ahead of the panic hook `ratatui::try_init`
/// installed, so a panic hands back a shell that doesn't capture the mouse.
fn release_mouse_on_panic() {
    let restore = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        releasing_first(release_mouse, || restore(info));
    }));
}

fn release_mouse() {
    let _ = execute!(std::io::stdout(), DisableMouseCapture);
}

fn releasing_first(release: impl FnOnce(), earlier_hook: impl FnOnce()) {
    release();
    earlier_hook();
}

/// The loop's exit once the terminal is restored. A stop signal wins over an
/// error from the loop or the restore: herdr going down hangs the tty up, which
/// can fail a draw before SIGHUP lands, so an error first awaits the hangup.
fn settle(
    result: Result<i32>,
    restored: std::io::Result<()>,
    stop: &AtomicI32,
    tty: &WatchedTty,
) -> Result<i32> {
    let failed = result.is_err() || restored.is_err();
    if failed && stop.load(Ordering::Relaxed) == 0 {
        tty.await_hangup(stop);
    }
    let signal = stop.load(Ordering::Relaxed);
    if signal != 0 {
        return Ok(128 + signal);
    }
    restored?;
    result
}

fn terminal_event(timeout: Duration) -> Result<Option<Event>> {
    if event::poll(timeout)? {
        return Ok(Some(event::read()?));
    }
    Ok(None)
}

/// The key an event stands for: a key press, or a wheel turn as Up or Down.
fn input_key(event: Event) -> Option<KeyEvent> {
    match event {
        Event::Key(key) if key.kind == KeyEventKind::Press => Some(key),
        Event::Mouse(mouse) => match mouse.kind {
            MouseEventKind::ScrollDown => Some(KeyEvent::from(KeyCode::Down)),
            MouseEventKind::ScrollUp => Some(KeyEvent::from(KeyCode::Up)),
            _ => None,
        },
        _ => None,
    }
}

/// The next key within `timeout`. Mouse events that stand for no key don't end
/// the wait: a pointer crossing the view sends hundreds a second, and each
/// return to the loop redraws. Any other event does, so a resize redraws at once.
fn next_key(
    next_event: &mut impl FnMut(Duration) -> Result<Option<Event>>,
    timeout: Duration,
) -> Result<Option<KeyEvent>> {
    let deadline = Instant::now() + timeout;
    let mut left = timeout;
    loop {
        let Some(event) = next_event(left)? else {
            return Ok(None);
        };
        let is_mouse = matches!(event, Event::Mouse(_));
        let key = input_key(event);
        left = deadline.saturating_duration_since(Instant::now());
        if key.is_some() || !is_mouse || left.is_zero() {
            return Ok(key);
        }
    }
}

/// Never touches herdr or the ledger itself, so keys and signals are handled
/// within a [`TICK`] however long a read takes. Saves a theme itself, so the
/// save can't wait behind a hung read and be lost on quit.
fn run_loop<B>(
    terminal: &mut Terminal<B>,
    mut app: App,
    (requests, responses): &(Sender<Request>, Receiver<Response>),
    watch: &Watch,
    mut next_event: impl FnMut(Duration) -> Result<Option<Event>>,
    stop: &AtomicI32,
    config: &std::path::Path,
) -> Result<i32>
where
    B: Backend,
    B::Error: Send + Sync + 'static,
{
    let send = |request: Request| {
        requests
            .send(request)
            .map_err(|_| anyhow!("herdr reader thread stopped"))
    };
    let mut shown = vec![];
    loop {
        let signal = stop.load(Ordering::Relaxed);
        if signal != 0 {
            return Ok(128 + signal);
        }
        if app.quit() {
            return Ok(0);
        }
        let now = Instant::now();
        while let Ok(response) = responses.try_recv() {
            app.apply(response, now)?;
        }
        for signal in watch.signals.try_iter() {
            match signal {
                Signal::Invalidated => app.invalidate(),
                Signal::Live(live) => app.set_live(live),
            }
        }
        let panes = app.panes();
        if panes != shown {
            watch.show(panes.clone());
            shown = panes;
        }
        if let Some(request) = app.tick(now) {
            send(request)?;
        }
        terminal.draw(|f| app.draw(f, now))?;
        let Some(key) = next_key(&mut next_event, TICK)? else {
            continue;
        };
        let ctrl_c =
            key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
        let code = if ctrl_c { KeyCode::Esc } else { key.code };
        match app.press(code, Instant::now()) {
            Some(Request::SaveTheme(palette)) => {
                app.apply(save_theme(config, palette), Instant::now())?
            }
            Some(request) => send(request)?,
            None => {}
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;
    use std::io::Write;
    use std::time::Duration;

    use crate::report::{FileMailboxes, Mailboxes};
    use crate::transcript_bench::turn_records;

    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::Cell;
    use ratatui::crossterm::event::{MouseButton, MouseEvent};
    use ratatui::style::{Color, Modifier};

    use super::*;
    use crate::authority::MemAuthority;
    use crate::herdr::fake::{FakeHerdr, FakeSubscriber, Which};
    use crate::herdr::{Agent, AgentStatus, Side};
    use crate::ledger::{AgentRecord, MemLedger};
    use crate::report::{self, Body, Entry};
    use std::time::SystemTime;

    #[test]
    #[cfg(unix)]
    fn a_clone_workers_heads_include_its_unpushed_commit_and_the_main_checkouts() {
        use crate::worktree::testing::{commit, git_in, head, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        commit(&clone, "unpushed");
        git_in(&repo, &["checkout", "-B", "feat/x"]);
        commit(&repo, "only in the main checkout");
        let record = AgentRecord {
            repo: repo.clone(),
            worktree: Some(clone.clone()),
            branch: Some("feat/x".into()),
            ..entry("w", None)
        };
        let member = crate::herd_view::member(&record, None, None, |r| r.branch.clone());
        let ledger = MemLedger([("w".to_string(), record)].into(), vec![]);

        let heads = branch_heads(&ledger)(&member);

        assert!(heads.contains(&head(&clone)), "{heads:?}");
        assert!(heads.contains(&head(&repo)), "{heads:?}");
    }

    #[test]
    #[cfg(unix)]
    fn a_clone_workers_packed_heads_are_read() {
        use crate::worktree::testing::{commit, git_in, head, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        commit(&clone, "unpushed");
        git_in(&clone, &["pack-refs", "--all"]);
        let (ledger, member) = clone_worker(&repo, &clone);

        let heads = branch_heads(&ledger)(&member);

        assert!(heads.contains(&head(&clone)), "{heads:?}");
    }

    #[test]
    #[cfg(unix)]
    fn a_clone_workers_heads_past_a_mebibyte_of_packed_refs_are_read() {
        use crate::worktree::testing::{commit, git_in, head, repo_with_origin};
        let root = tempfile::tempdir().unwrap();
        let repo = repo_with_origin(root.path());
        let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
        commit(&clone, "unpushed");
        let clone_head = head(&clone);
        git_in(&clone, &["pack-refs", "--all"]);
        let packed = clone.join(".git/packed-refs");
        let original = std::fs::read_to_string(&packed).unwrap();
        let (header, refs) = original.split_once('\n').unwrap();
        let filler: String = (0..20_000)
            .map(|n| format!("{clone_head} refs/tags/filler-é-{n:05}\n"))
            .collect();
        assert!(filler.len() > 1 << 20);
        std::fs::write(&packed, format!("{header}\n{filler}{refs}")).unwrap();
        let (ledger, member) = clone_worker(&repo, &clone);

        let heads = branch_heads(&ledger)(&member);

        assert!(heads.contains(&clone_head), "{heads:?}");
    }

    /// A worker can swap its clone's `.git`, or a ref in it, for a FIFO; the
    /// view's read must not block on one.
    #[test]
    #[cfg(unix)]
    fn a_fifo_planted_in_a_clone_doesnt_hang_the_gate_lookup() {
        use crate::worktree::testing::{head, repo_with_origin};
        for planted in [".git", ".git/refs/heads/feat/x"] {
            let root = tempfile::tempdir().unwrap();
            let repo = repo_with_origin(root.path());
            let clone = crate::worktree::ensure_worktree(&repo, "feat/x", None).unwrap();
            let fifo = clone.join(planted);
            if planted == ".git" {
                std::fs::rename(&fifo, clone.join(".git2")).unwrap();
            } else {
                std::fs::remove_file(&fifo).unwrap();
            }
            let made = std::process::Command::new("mkfifo").arg(&fifo).status();
            assert!(made.unwrap().success(), "{planted}");
            crate::worktree::testing::git_in(&repo, &["checkout", "-B", "feat/x"]);
            let main_head = head(&repo);
            let (ledger, member) = clone_worker(&repo, &clone);
            let (sent, read) = std::sync::mpsc::channel();

            std::thread::spawn(move || sent.send(branch_heads(&ledger)(&member)).unwrap());

            let heads = read.recv_timeout(Duration::from_secs(20));
            assert_eq!(heads, Ok(vec![main_head]), "{planted}");
        }
    }

    fn clone_worker(repo: &std::path::Path, clone: &std::path::Path) -> (MemLedger, Member) {
        let record = AgentRecord {
            repo: repo.to_path_buf(),
            worktree: Some(clone.to_path_buf()),
            branch: Some("feat/x".into()),
            ..entry("w", None)
        };
        let member = crate::herd_view::member(&record, None, None, |r| r.branch.clone());
        (
            MemLedger([("w".to_string(), record)].into(), vec![]),
            member,
        )
    }

    pub(super) fn entry(name: &str, herd: Option<&str>) -> AgentRecord {
        AgentRecord {
            started_by: None,
            host: None,
            name: name.into(),
            pane_id: format!("w1:p{name}"),
            env_pane_id: None,
            env_pane_shell: None,
            tab_id: None,
            session_id: Some(format!("sess-{name}")),
            repo: "/nonexistent/repo".into(),
            worktree: Some(format!("/nonexistent/wt-{name}").into()),
            branch: None,
            workspace: "w1".into(),
            workspace_label: Some("main".into()),
            claude_args: vec![],
            prompt: None,
            prompt_sent: true,
            created: "2026-11-01T00:00:00Z".into(),
            retired: false,
            retired_at: None,
            outcome: None,
            released_at: None,
            herd: herd.map(str::to_string),
            shepherd: None,
            template: None,
            params: None,
            socket: None,
            process: None,
            role: None,
            attended: None,
            restarted_at: None,
            no_slot: false,
            fold: false,
            after_merge: None,
            merged_prs: Default::default(),
            unsandboxed: None,
            sockets_unblocked: None,
            claude_config_dir: None,
            earlier: vec![],
            unknown: Default::default(),
        }
    }

    fn agent(name: Option<&str>, pane: &str, status: AgentStatus) -> Agent {
        Agent {
            name: name.map(str::to_string),
            pane_id: pane.into(),
            tab_id: pane.replace(":p", ":t"),
            status,
            session_id: name.map(|n| format!("sess-{n}")),
            launch_pending: false,
            cwd: Some("/src/elsewhere".into()),
            title: Some("poking around".into()),
            display_agent: None,
        }
    }

    /// prs: a (working), b (blocked); ungrouped: c (idle), old (gone);
    /// retired: done-1; one stray.
    fn ledger() -> MemLedger {
        let mut retired = entry("done-1", Some("old-herd"));
        retired.retired = true;
        let mut ledger = MemLedger::default();
        for e in [
            entry("a", Some("prs")),
            entry("b", Some("prs")),
            entry("c", None),
            entry("old", None),
            retired,
        ] {
            ledger.0.insert(e.name.clone(), e);
        }
        ledger
    }

    fn herdr() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("a"), "w1:pa", AgentStatus::Working))
            .with_raw_agent(agent(Some("b"), "w1:pb", AgentStatus::Blocked))
            .with_raw_agent(agent(Some("c"), "w1:pc", AgentStatus::Idle))
            .with_raw_agent(agent(None, "w2:p7", AgentStatus::Idle))
    }

    fn app(herdr: &FakeHerdr, ledger: &MemLedger, now: Instant) -> App {
        themed(truecolor(), herdr, ledger, now)
    }

    fn themed(theme: Theme, herdr: &FakeHerdr, ledger: &MemLedger, now: Instant) -> App {
        let mut app = App::new(Options::default(), theme);
        let request = app.tick(now).expect("first read is due");
        app.apply(serve_quiet(request, herdr, ledger), now).unwrap();
        app
    }

    #[test]
    fn a_member_live_in_its_pane_on_another_session_shows_its_status_with_the_mismatch() {
        let now = Instant::now();
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("a"), "w1:pa", AgentStatus::Working))
            .with_raw_agent(agent(Some("b"), "w1:pb", AgentStatus::Blocked))
            .with_raw_agent(Agent {
                session_id: Some("sess-new".into()),
                ..agent(Some("c"), "w1:pc", AgentStatus::Idle)
            });
        let shown = text(&render(&app(&herdr, &ledger(), now), now)).join("\n");
        assert!(shown.contains("○ c     idle, session mismatch "), "{shown}");
        assert!(
            shown.contains(crate::status::SESSION_MISMATCH_LEGEND),
            "{shown}"
        );
        assert!(shown.contains(crate::status::GONE_LEGEND), "{shown}");
    }

    fn paused_app(pause: &str, now: Instant) -> App {
        paused_app_on(&ledger(), pause, now)
    }

    fn paused_app_on(ledger: &MemLedger, pause: &str, now: Instant) -> App {
        let root = config_dir(&[("prs", "repo = \"/r\"\n")], None);
        std::fs::create_dir(root.path().join("paused")).unwrap();
        std::fs::write(root.path().join("paused/prs"), pause).unwrap();
        app_in(root.path(), &herdr(), ledger, now)
    }

    #[test]
    fn a_paused_herds_title_adds_a_light_orange_badge_with_its_reason() {
        let now = Instant::now();
        let app = paused_app(
            r#"{"since": "2026-11-05T09:00:00Z", "reason": "freeze"}"#,
            now,
        );

        let terminal = render(&app, now);

        assert!(
            title_row(&terminal, "prs").starts_with("│╭ prs  ⏸ freeze ─"),
            "{:#?}",
            lines(&terminal)
        );
        assert_eq!(at(&terminal, "⏸ freeze").fg, LIGHT_ORANGE);
        assert_eq!(at(&terminal, "freeze").fg, LIGHT_ORANGE);
    }

    #[test]
    fn a_herd_paused_without_a_reason_shows_only_the_badge() {
        let now = Instant::now();
        let app = paused_app(r#"{"since": "2026-11-05T09:00:00Z"}"#, now);

        let terminal = render(&app, now);

        assert!(
            title_row(&terminal, "prs").starts_with("│╭ prs  ⏸ paused ─"),
            "{:#?}",
            lines(&terminal)
        );
    }

    const QUEUED_HERD: &str = r#"
repo = "/r"
[template.pr]
params = ["n"]
prompt = "go"
[queue]
template = "pr"
source = "true"
max = 3
"#;

    /// A config dir holding each herd file and, if given, `config.toml`.
    fn config_dir(herds: &[(&str, &str)], config: Option<&str>) -> tempfile::TempDir {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("herds")).unwrap();
        for (name, text) in herds {
            std::fs::write(root.path().join(format!("herds/{name}.toml")), text).unwrap();
        }
        if let Some(config) = config {
            std::fs::write(root.path().join("config.toml"), config).unwrap();
        }
        root
    }

    /// The app after one read with herd files and pauses under `root`.
    fn app_in(root: &std::path::Path, herdr: &FakeHerdr, ledger: &MemLedger, now: Instant) -> App {
        let mail = quiet_mail(ledger).path().to_path_buf();
        app_in_with_mail(root, herdr, ledger, &mail, now)
    }

    fn app_in_with_mail(
        root: &std::path::Path,
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        mail: &std::path::Path,
        now: Instant,
    ) -> App {
        let mut app = App::new(Options::default(), truecolor());
        let request = app.tick(now).unwrap();
        app.apply(serve_under(root, mail, request, herdr, ledger), now)
            .unwrap();
        app
    }

    /// `request` served with herd files and pauses under `root`.
    fn serve_under(
        root: &std::path::Path,
        mail: &std::path::Path,
        request: Request,
        herdr: &FakeHerdr,
        ledger: &MemLedger,
    ) -> Response {
        let dirs = Dirs {
            local_mailboxes: mail.into(),
            herds: herd::Paths::under(root),
            config: root.join("config.toml"),
            ..nowhere()
        };
        let authority = MemAuthority::new(ledger.clone())
            .paused_in(&root.join("paused"))
            .herds_in(root);
        serve_in(request, herdr, authority, &dirs)
    }

    /// The top border of the box titled `herd`.
    fn title_row(terminal: &Terminal<TestBackend>, herd: &str) -> String {
        let lines = lines(terminal);
        lines
            .iter()
            .find(|l| l.contains(&format!("╭ {herd} ")))
            .unwrap_or_else(|| panic!("no box {herd} in {lines:#?}"))
            .clone()
    }

    #[test]
    fn a_herd_title_counts_gone_members_but_not_its_lead_or_retired_ones_against_its_queue_max() {
        let mut ledger = ledger();
        let mut lead = entry("prs-lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        let mut retired = entry("retired-1", Some("prs"));
        retired.retired = true;
        let gone = entry("gone-1", Some("prs"));
        for e in [lead, retired, gone] {
            ledger.0.insert(e.name.clone(), e);
        }
        let root = config_dir(&[("prs", QUEUED_HERD)], None);
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger, now);

        assert!(
            title_row(&render_tall(&app, now), "prs").starts_with("│╭ prs · 3/3 slots ─"),
            "{:#?}",
            lines(&render_tall(&app, now))
        );
    }

    #[test]
    fn a_herd_whose_file_cant_be_read_shows_unknown_slots_and_why() {
        let root = config_dir(&[], None);
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger(), now);

        let terminal = render_tall(&app, now);
        assert!(title_row(&terminal, "prs").starts_with("│╭ prs · ? slots ─"));
        assert!(
            notes_from(&terminal, "prs: ").contains("prs.toml"),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_broken_config_toml_keeps_slots_turns_every_chip_off_and_says_so_once() {
        let herd = format!("{QUEUED_HERD}[lead]\nprompt = \"lead\"\nmerge = true\n");
        let other = "repo = \"/r\"\n[lead]\nprompt = \"lead\"\n";
        let mut ledger = ledger();
        let e = entry("o", Some("other"));
        ledger.0.insert(e.name.clone(), e);
        let root = config_dir(&[("prs", &herd), ("other", other)], Some("[lead_defaults"));
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger, now);

        let terminal = render_at(&app, now, 72, 40);
        assert!(
            title_row(&terminal, "prs").starts_with("│╭ prs · 2/3 slots  merge install"),
            "{:#?}",
            lines(&terminal)
        );
        let y = pos(&terminal, "prs · 2/3 slots").1;
        let row = &lines(&terminal)[y as usize];
        let x = row[..row.find("merge").unwrap()].chars().count() as u16;
        let merge = cell(&terminal, (x, y));
        assert!(
            merge.modifier.contains(Modifier::DIM) && merge.fg != ORANGE,
            "the herd file's merge = true is off, as the lead's hook enforces"
        );
        let problems = lines(&terminal)
            .iter()
            .filter(|l| l.starts_with("│ lead switches: "))
            .count();
        assert_eq!(problems, 1, "{:#?}", lines(&terminal));
    }

    #[test]
    fn a_long_pause_reason_shows_ahead_of_the_switch_chips_at_120_columns() {
        let herd = "repo = \"/r\"\n[lead]\nprompt = \"lead\"\n";
        let root = config_dir(&[("prs", herd)], None);
        std::fs::create_dir(root.path().join("paused")).unwrap();
        let reason = "x".repeat(80);
        let pause = format!(r#"{{"since": "2026-11-05T09:00:00Z", "reason": "{reason}"}}"#);
        std::fs::write(root.path().join("paused/prs"), pause).unwrap();
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger(), now);

        let terminal = render_at(&app, now, 120, 30);
        assert!(
            title_row(&terminal, "prs").starts_with(&format!("│╭ prs  ⏸ {}╮", "x".repeat(68))),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_paused_herd_with_a_long_name_keeps_its_badge_and_reason_ahead_of_the_chips_at_120_columns()
    {
        let herd = "repo = \"/r\"\n[lead]\nprompt = \"lead\"\n";
        let root = config_dir(&[("loopherd-cards", herd)], None);
        std::fs::create_dir(root.path().join("paused")).unwrap();
        let pause = r#"{"since": "2026-11-05T09:00:00Z", "reason": "freeze for release"}"#;
        std::fs::write(root.path().join("paused/loopherd-cards"), pause).unwrap();
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger(), now);

        let terminal = render_at(&app, now, 120, 30);
        assert!(
            title_row(&terminal, "loopherd-cards")
                .starts_with("│╭ loopherd-cards  ⏸ freeze for release  merge install"),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_paused_herds_badge_shows_whole_beside_the_detail_on_a_wide_pane() {
        let herd = "repo = \"/r\"\n[lead]\nprompt = \"lead\"\n";
        let root = config_dir(&[("loopherd-ui", herd)], None);
        std::fs::create_dir(root.path().join("paused")).unwrap();
        let pause = r#"{"since": "2026-11-05T09:00:00Z", "reason": "freeze"}"#;
        std::fs::write(root.path().join("paused/loopherd-ui"), pause).unwrap();
        let mut ledger = ledger();
        for name in ["a", "b"] {
            ledger.0.get_mut(name).unwrap().herd = Some("loopherd-ui".into());
        }
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger, now);

        let terminal = render_at(&app, now, 250, 30);
        assert!(
            title_row(&terminal, "loopherd-ui").starts_with(
                "│╭ loopherd-ui  ⏸ freeze  merge install rebase tasks design dialogs ready ╮╭ b "
            ),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_herd_with_a_lead_shows_its_switches_orange_when_on_and_dim_when_off() {
        let herd = "repo = \"/r\"\n[lead]\nprompt = \"lead\"\nmerge = true\nrebase = false\n";
        let defaults = "[lead_defaults]\ninstall = true\nrebase = true\n";
        let root = config_dir(&[("prs", herd)], Some(defaults));
        let now = Instant::now();

        let app = app_in(root.path(), &herdr(), &ledger(), now);

        let terminal = render_tall(&app, now);
        assert!(
            title_row(&terminal, "prs")
                .starts_with("│╭ prs  merge install rebase tasks design dialogs ready ─"),
            "{:#?}",
            lines(&terminal)
        );
        let x = |name: &str| pos(&terminal, &format!(" {name} ")).0 + 1;
        let y = pos(&terminal, " merge ").1;
        let on = |name: &str| cell(&terminal, (x(name), y)).fg == ORANGE;
        let dim = |name: &str| {
            cell(&terminal, (x(name), y))
                .modifier
                .contains(Modifier::DIM)
        };
        assert!(on("merge"), "from the herd file");
        assert!(on("install"), "from lead_defaults");
        assert!(dim("rebase"), "the herd file over lead_defaults");
        assert!(
            dim("tasks") && dim("design") && dim("dialogs") && dim("ready"),
            "off when neither sets it"
        );
    }

    fn refresh(app: &mut App, herdr: &FakeHerdr, ledger: &MemLedger, now: Instant) {
        let response = serve_quiet(Request::Read(app.options), herdr, ledger);
        app.apply(response, now).unwrap();
    }

    /// A mailbox per ledger member holding only its `start`.
    fn quiet_mail(ledger: &MemLedger) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for name in ledger.0.keys() {
            post(dir.path(), name, Body::Start { resumed: false });
        }
        dir
    }

    /// A question is marked as waiting in `name`'s pane, as `report` marks it.
    fn post(dir: &std::path::Path, name: &str, body: Body) {
        if matches!(body, Body::Question { .. }) {
            crate::awaiting::mark(&FileMailboxes::at(dir), &format!("w1:p{name}"), name).unwrap();
        }
        FileMailboxes::at(dir)
            .append(name, &Entry::new(SystemTime::now(), body))
            .unwrap();
    }

    fn stop() -> Body {
        Body::Stop(report::Stop {
            background: report::Tally::Known(report::Background::default()),
            crons: report::Tally::Known(0),
            error: None,
            context: None,
            limit: None,
            window: None,
            session: None,
        })
    }

    fn question(text: &str) -> Body {
        Body::Question { text: text.into() }
    }

    fn done(text: &str) -> Body {
        Body::Done { text: text.into() }
    }

    /// Herd files for the fixtures' herds, with neither a queue nor a lead.
    fn plain_herds() -> herd::Paths {
        herd::Paths::under(std::path::Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/view"
        )))
    }

    pub(super) fn dirs(mailboxes: &std::path::Path) -> Dirs {
        Dirs {
            local_mailboxes: mailboxes.into(),
            herds: plain_herds(),
            watch_locks: WatchLocks::in_dir(mailboxes),
            config: "/nonexistent/config.toml".into(),
            herdr_config: None,
            view_pane: None,
            cwd: "/repo".into(),
            followed: None,
        }
    }

    /// [`serve_whole`] without the shepherds' box, which would push down the
    /// member tables that most tests here lay out.
    fn serve_in(
        request: Request,
        herdr: &FakeHerdr,
        authority: MemAuthority,
        dirs: &Dirs,
    ) -> Response {
        let mut response = serve_whole(request, herdr, authority, dirs);
        if let Response::Read(_, Ok(read)) = &mut response {
            read.0.view.shepherds.clear();
        }
        response
    }

    /// [`serve`] with `authority` keeping its mailboxes where `dirs` says.
    pub(super) fn serve_whole(
        request: Request,
        herdr: &FakeHerdr,
        authority: MemAuthority,
        dirs: &Dirs,
    ) -> Response {
        serve(
            request,
            herdr,
            &authority.with_mailboxes(&dirs.local_mailboxes),
            dirs,
            &mut transcripts(),
        )
    }

    fn transcripts() -> Transcripts {
        Transcripts::new(none_backgrounded, Instant::now)
    }

    pub(super) fn none_backgrounded(_: &BTreeSet<String>, _: &std::path::Path) -> BTreeSet<String> {
        BTreeSet::new()
    }

    /// The view as its loop runs it, in `claude`'s dir, on a clock the test
    /// moves: a tick's request is the only way to a read.
    struct Loop {
        herdr: FakeHerdr,
        authority: MemAuthority,
        mail: tempfile::TempDir,
        now: std::rc::Rc<std::cell::Cell<Instant>>,
        transcripts: Transcripts,
        app: App,
    }

    impl Loop {
        fn new(
            ledger: &MemLedger,
            backgrounded: impl Fn(&BTreeSet<String>, &std::path::Path) -> BTreeSet<String>
            + Send
            + Sync
            + 'static,
        ) -> Loop {
            let mail = quiet_mail(ledger);
            let now = std::rc::Rc::new(std::cell::Cell::new(Instant::now()));
            let clock = now.clone();
            Loop {
                herdr: herdr(),
                authority: MemAuthority::new(ledger.clone()).with_mailboxes(mail.path()),
                mail,
                now,
                transcripts: Transcripts::new(backgrounded, move || clock.get()),
                app: App::new(Options::default(), truecolor()),
            }
        }

        /// Whether a tick at `now` read, and the view it leaves.
        fn step(&mut self, now: Instant) -> (bool, String) {
            self.now.set(now);
            let request = self.app.tick(now);
            let served = request.is_some();
            if let Some(request) = request {
                let (herdr, dirs) = (&self.herdr, dirs(self.mail.path()));
                let response = serve(
                    request,
                    herdr,
                    &self.authority,
                    &dirs,
                    &mut self.transcripts,
                );
                self.app.apply(response, now).unwrap();
            }
            let shown = lines(&render_at(&self.app, now, 120, 30)).concat();
            (served, shown)
        }
    }

    fn nowhere() -> Dirs {
        dirs(std::path::Path::new("/nonexistent"))
    }

    fn serve_quiet(request: Request, herdr: &FakeHerdr, ledger: &MemLedger) -> Response {
        serve_in(
            request,
            herdr,
            MemAuthority::new(ledger.clone()),
            &dirs(quiet_mail(ledger).path()),
        )
    }

    /// The app after one read with `mailboxes`.
    fn app_with_mail(
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        mailboxes: &std::path::Path,
        now: Instant,
    ) -> App {
        let mut app = App::new(Options::default(), truecolor());
        let request = app.tick(now).unwrap();
        app.apply(
            serve_in(
                request,
                herdr,
                MemAuthority::new(ledger.clone()),
                &dirs(mailboxes),
            ),
            now,
        )
        .unwrap();
        app
    }

    /// The banner: the window's first row inside its border.
    fn banner(terminal: &Terminal<TestBackend>) -> String {
        text(terminal).swap_remove(1)
    }

    #[test]
    fn the_banner_counts_waiting_questions_and_blocked_members_in_bold_orange() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "c", question("which base?"));
        let terminal = render(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(
            banner(&terminal),
            "⚑ 1 question · 1 blocked — c question, b blocked"
        );
        for x in [2, 30] {
            let c = cell(&terminal, (x, 1));
            assert_eq!(c.fg, ORANGE, "x {x}");
            assert!(c.modifier.contains(Modifier::BOLD), "x {x}");
        }
    }

    #[test]
    fn with_herdr_unreachable_the_blocked_count_is_unknown_not_zero() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.unreachable = true;
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(banner(&render(&app, now)), "⚑ 0 questions · ? blocked");
        post(mail.path(), "c", question("which base?"));
        let mut app = app;
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render(&app, now)),
            "⚑ 1 question · ? blocked — c question"
        );
    }

    #[test]
    fn with_herdrs_agent_list_malformed_the_blocked_count_is_unknown() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.malformed_agents = true;
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(banner(&render(&app, now)), "⚑ 0 questions · ? blocked");
    }

    fn refresh_with_mail(
        app: &mut App,
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        mailboxes: &std::path::Path,
        now: Instant,
    ) {
        let response = serve_in(
            Request::Read(app.options),
            herdr,
            MemAuthority::new(ledger.clone()),
            &dirs(mailboxes),
        );
        app.apply(response, now).unwrap();
    }

    #[test]
    fn with_nothing_waiting_the_banner_is_a_dim_nothing_waiting_on_you() {
        let ledger = ledger();
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("a"), "w1:pa", AgentStatus::Working))
            .with_raw_agent(agent(Some("b"), "w1:pb", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        let terminal = render(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(banner(&terminal), "nothing waiting on you");
        assert!(cell(&terminal, (2, 1)).modifier.contains(Modifier::DIM));
    }

    /// The fixtures with `dog`, an ungrouped idle member.
    fn with_live_dog() -> (FakeHerdr, MemLedger) {
        let mut ledger = ledger();
        ledger.0.insert("dog".into(), entry("dog", None));
        let dog = agent(Some("dog"), "w1:pdog", AgentStatus::Idle);
        (herdr().with_raw_agent(dog), ledger)
    }

    #[test]
    fn the_banner_names_members_as_far_as_the_width_allows_then_an_ellipsis() {
        let (herdr, ledger) = with_live_dog();
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        for name in ["a", "c", "dog"] {
            post(mail.path(), name, question("?"));
        }
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render_at(&app, now, 48, 14)),
            "⚑ 3 questions · 1 blocked — a question …"
        );
        assert_eq!(
            banner(&render_at(&app, now, 72, 14)),
            "⚑ 3 questions · 1 blocked — a question, c question, dog question …"
        );
        assert_eq!(
            banner(&render_at(&app, now, 80, 14)),
            "⚑ 3 questions · 1 blocked — a question, c question, dog question, b blocked"
        );
    }

    #[test]
    fn the_banner_reserves_the_ellipsis_by_its_width_not_its_bytes() {
        let (herdr, ledger) = with_live_dog();
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        for name in ["a", "c", "dog"] {
            post(mail.path(), name, question("?"));
        }
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render_at(&app, now, 55, 14)),
            "⚑ 3 questions · 1 blocked — a question, c question …"
        );
        assert_eq!(
            banner(&render_at(&app, now, 54, 14)),
            "⚑ 3 questions · 1 blocked — a question …"
        );
    }

    #[test]
    fn the_banner_measures_a_wide_name_by_the_columns_it_takes() {
        let mut ledger = ledger();
        let wide = entry("日本語日本語日本語", None);
        ledger.0.insert(wide.name.clone(), wide);
        let live = agent(
            Some("日本語日本語日本語"),
            "w1:p日本語日本語日本語",
            AgentStatus::Idle,
        );
        let (herdr, now) = (herdr().with_raw_agent(live), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "日本語日本語日本語", question("?"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render_at(&app, now, 52, 14)),
            "⚑ 1 question · 1 blocked …"
        );
        // The test buffer shows a blank cell after each double-width glyph.
        let wide_fits = banner(&render_at(&app, now, 64, 14)).replace(' ', "");
        assert!(
            wide_fits.ends_with("—日本語日本語日本語question…"),
            "{wide_fits}"
        );
    }

    #[test]
    fn a_question_waits_in_the_banner_until_an_answer_or_a_start_whatever_else_is_reported() {
        let (herdr, ledger) = with_live_dog();
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", question("restarted since"));
        post(mail.path(), "a", Body::Start { resumed: false });
        post(mail.path(), "c", question("finished anyway"));
        post(mail.path(), "c", done("PR opened"));
        post(mail.path(), "dog", question("still open"));
        post(mail.path(), "dog", Body::Note { text: "fyi".into() });
        post(mail.path(), "dog", stop());
        post(mail.path(), "old", question("gone since"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render(&app, now)),
            "⚑ 2 questions · 1 blocked — c question, dog question, b blocked"
        );

        post(mail.path(), "c", Body::Answered {});
        post(mail.path(), "dog", Body::Answered {});
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render(&app, now)),
            "⚑ 0 questions · 1 blocked — b blocked"
        );
    }

    #[test]
    fn a_member_at_a_dialog_with_a_question_counts_once_and_shows_the_dialog_first() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", question("which base?"));
        record_block(mail.path(), "b", "permission: Bash rm a");
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 160, 24);
        assert_eq!(banner(&terminal), "⚑ 0 questions · 1 blocked — b blocked");
        let shown = pane_text(&terminal, "b");
        assert_eq!(shown[1], "permission: Bash rm a", "{shown:#?}");
        assert!(
            shown[2].starts_with("question for you or the shepherd, waiting 0m since 20"),
            "{shown:#?}"
        );
        assert_eq!(shown[3], "which base?", "{shown:#?}");
    }

    #[test]
    fn a_retired_members_mailbox_is_not_counted() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "done-1", question("left behind"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            banner(&render(&app, now)),
            "⚑ 0 questions · 1 blocked — b blocked"
        );
        let request = app.press(KeyCode::Char('a'), now).unwrap();
        app.apply(
            serve_in(
                request,
                &herdr,
                MemAuthority::new(ledger.clone()),
                &dirs(mail.path()),
            ),
            now,
        )
        .unwrap();
        assert_eq!(
            banner(&render(&app, now)),
            "⚑ 0 questions · 1 blocked — b blocked",
            "nor when `a` lists the retired"
        );
    }

    #[test]
    fn a_missing_or_unreadable_mailbox_warns_without_hiding_the_others_counts() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "c", question("which base?"));
        std::fs::remove_file(mail.path().join("a/mailbox.jsonl")).unwrap();
        std::fs::remove_file(mail.path().join("old/mailbox.jsonl")).unwrap();
        std::fs::create_dir(mail.path().join("old/mailbox.jsonl")).unwrap();
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let path = mail.path().join("old/mailbox.jsonl");
        let terminal = render_fitting(&app, now, 400, 30, &path);
        assert_eq!(
            banner(&terminal),
            "⚑ 1 question · 1 blocked — c question, b blocked"
        );
        let shown = text(&terminal);
        assert!(
            shown.contains(&"warning: a: no mailbox".to_string()),
            "{shown:#?}"
        );
        let path = path.display();
        let warning = format!(
            "warning: old: unreadable {path}: isn't a plain file; \
             fix: remove or replace {path} with a plain file"
        );
        assert!(shown.contains(&warning), "{shown:#?}");
    }

    #[test]
    fn an_unreadable_flat_mailbox_warns_naming_that_file() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let flat = mail.path().join("old.jsonl");
        std::fs::create_dir(&flat).unwrap();
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = text(&render_fitting(&app, now, 400, 30, &flat));
        let flat = flat.display();
        let warning = format!(
            "warning: old: unreadable {flat}: isn't a plain file; \
             fix: remove or replace {flat} with a plain file"
        );
        assert!(shown.contains(&warning), "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains("bad line")), "{shown:#?}");
    }

    #[test]
    fn an_unreadable_mailbox_is_named_by_the_file_that_failed_not_by_what_exists_here() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        std::fs::remove_file(mail.path().join("old/mailbox.jsonl")).unwrap();
        std::fs::create_dir(mail.path().join("old/mailbox.jsonl")).unwrap();
        let local = tempfile::tempdir().unwrap();
        let mut app = App::new(Options::default(), truecolor());
        let request = app.tick(now).unwrap();
        let authority = MemAuthority::new(ledger.clone()).with_mailboxes(mail.path());
        let served = serve(
            request,
            &herdr,
            &authority,
            &dirs(local.path()),
            &mut transcripts(),
        );
        app.apply(served, now).unwrap();
        let path = local.path().join("old/mailbox.jsonl");
        let shown = text(&render_fitting(&app, now, 400, 30, &path));
        let path = path.display();
        let warning = format!(
            "warning: old: unreadable {path}: isn't a plain file; \
             fix: remove or replace {path} with a plain file"
        );
        assert!(shown.contains(&warning), "{shown:#?}");
    }

    #[test]
    fn an_unreadable_lone_flat_mailbox_warns_naming_that_file() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        std::fs::remove_dir_all(mail.path().join("old")).unwrap();
        let flat = mail.path().join("old.jsonl");
        std::fs::create_dir(&flat).unwrap();
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = text(&render_fitting(&app, now, 400, 30, &flat));
        let flat = flat.display();
        let warning = format!(
            "warning: old: unreadable {flat}: isn't a plain file; \
             fix: remove or replace {flat} with a plain file"
        );
        assert!(shown.contains(&warning), "{shown:#?}");
    }

    #[test]
    fn mailbox_warnings_take_a_line_each_and_never_push_herdrs_problem_off_screen() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.unreachable = true;
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        let mut a = std::fs::OpenOptions::new()
            .append(true)
            .open(mail.path().join("a/mailbox.jsonl"))
            .unwrap();
        std::io::Write::write_all(&mut a, "not json\n".repeat(8).as_bytes()).unwrap();
        std::fs::remove_file(mail.path().join("c/mailbox.jsonl")).unwrap();
        let terminal = render(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        let shown = text(&terminal);
        assert!(
            shown
                .iter()
                .any(|l| l.starts_with("warning: herdr unreachable")),
            "{shown:#?}"
        );
        assert!(
            shown.contains(&"warning: a: 8 bad lines in its mailbox".to_string()),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_report_the_view_has_shown_is_still_printed_by_a_later_reports() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "c", question("which base?"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert!(banner(&render(&app, now)).contains("c question"));
        let filter = report::Filter {
            names: &[],
            herd: None,
            all: false,
            since: None,
            tail: None,
        };
        let printed = FileMailboxes::at(mail.path())
            .reports(&ledger, &filter)
            .unwrap();
        assert!(
            printed.lines.iter().any(|l| l.contains("which base?")),
            "{:#?}",
            printed.lines
        );
    }

    /// Truecolor `purple-orange`, whose colors the constants below name.
    fn truecolor() -> Theme {
        purple_orange(Some("truecolor"), false)
    }

    fn purple_orange(colorterm: Option<&str>, no_color: bool) -> Theme {
        let theme = Theme::from_env(colorterm, no_color);
        theme.in_palette(Palette::PurpleOrange, None).0
    }

    fn render(app: &App, now: Instant) -> Terminal<TestBackend> {
        render_at(app, now, 72, 24)
    }

    /// Tall enough to show every panel the fixtures make.
    fn render_tall(app: &App, now: Instant) -> Terminal<TestBackend> {
        render_at(app, now, 72, 30)
    }

    fn render_at(app: &App, now: Instant, width: u16, height: u16) -> Terminal<TestBackend> {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|f| app.draw(f, now)).unwrap();
        terminal
    }

    /// [`render_at`], widened by twice `path`'s length, so a line naming it up to
    /// twice never wraps however long the test's temp dir is.
    fn render_fitting(
        app: &App,
        now: Instant,
        width: u16,
        height: u16,
        path: &std::path::Path,
    ) -> Terminal<TestBackend> {
        let path = u16::try_from(path.as_os_str().len()).unwrap();
        render_at(app, now, width + 2 * path, height)
    }

    fn lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buffer = terminal.backend().buffer();
        let width = buffer.area.width as usize;
        buffer
            .content
            .chunks(width)
            .map(|row| {
                let line: String = row.iter().map(|c| c.symbol()).collect();
                line.trim_end().to_string()
            })
            .collect()
    }

    /// `phosphor`'s border.
    const GREEN: Color = Color::Rgb(0x05, 0xdf, 0x72);
    const PURPLE: Color = Color::Rgb(150, 50, 230);
    const ORANGE: Color = Color::Rgb(255, 154, 31);
    const LIGHT_ORANGE: Color = Color::Rgb(255, 192, 77);
    const GREY_VIOLET: Color = Color::Rgb(120, 110, 140);
    const SOFT_VIOLET: Color = Color::Rgb(160, 165, 190);
    const NEAR_BLACK: Color = Color::Rgb(20, 16, 28);

    /// Each row with the window's and boxes' side borders trimmed off.
    fn text(terminal: &Terminal<TestBackend>) -> Vec<String> {
        lines(terminal)
            .into_iter()
            .map(|l| l.trim_matches(['│', ' ']).to_string())
            .collect()
    }

    /// Where `needle` first appears below the banner.
    fn pos(terminal: &Terminal<TestBackend>, needle: &str) -> (u16, u16) {
        let lines = lines(terminal);
        let (y, line) = lines
            .iter()
            .enumerate()
            .skip(2)
            .find(|(_, l)| l.contains(needle))
            .unwrap_or_else(|| panic!("no {needle:?} in {lines:#?}"));
        let x = line[..line.find(needle).unwrap()].chars().count();
        (x as u16, y as u16)
    }

    fn cell(terminal: &Terminal<TestBackend>, (x, y): (u16, u16)) -> Cell {
        terminal.backend().buffer()[(x, y)].clone()
    }

    fn at(terminal: &Terminal<TestBackend>, needle: &str) -> Cell {
        cell(terminal, pos(terminal, needle))
    }

    /// Whether every cell of the row from `text` to the box's border is dimmed.
    fn dimmed(terminal: &Terminal<TestBackend>, text: &str) -> bool {
        let (x, y) = pos(terminal, text);
        (x..terminal.backend().buffer().area.width)
            .map(|x| cell(terminal, (x, y)))
            .take_while(|c| c.symbol() != "│")
            .filter(|c| c.symbol() != " ")
            .all(|c| c.modifier.contains(Modifier::DIM))
    }

    /// The notes from the one starting `start` down to the footer, with
    /// wrapped lines joined back up.
    fn notes_from(terminal: &Terminal<TestBackend>, start: &str) -> String {
        let lines = lines(terminal);
        let first = lines
            .iter()
            .position(|l| l.starts_with(&format!("│ {start}")))
            .unwrap_or_else(|| panic!("no note {start:?} in {lines:#?}"));
        let width = terminal.backend().buffer().area.width as usize - 3;
        let footer = lines.len() - 2;
        lines[first..footer]
            .iter()
            .map(|l| l.chars().skip(2).take(width).collect::<String>())
            .collect()
    }

    /// The note rows between the panels and the footer, borders trimmed.
    fn shown_notes(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let lines = lines(terminal);
        let footer = lines.len() - 2;
        let mut notes: Vec<String> = lines[..footer]
            .iter()
            .rev()
            .take_while(|l| l.starts_with("│ ") && !l.starts_with("│ ⚑"))
            .map(|l| l.trim_matches(['│', ' ']).to_string())
            .collect();
        notes.reverse();
        notes
    }

    /// The glyph leading member `name`'s row.
    fn glyph(terminal: &Terminal<TestBackend>, name: &str) -> Cell {
        let (x, y) = pos(terminal, &format!(" {name} "));
        cell(terminal, (x - 1, y))
    }

    /// The text of the row on the selection's orange.
    fn selected(terminal: &Terminal<TestBackend>) -> String {
        let buffer = terminal.backend().buffer();
        let y = (0..buffer.area.height)
            .find(|&y| (0..buffer.area.width).any(|x| buffer[(x, y)].bg == ORANGE))
            .expect("a selected row");
        text(terminal).swap_remove(y as usize)
    }

    #[test]
    fn renders_the_status_core_with_gone_greyed_the_strays_count_and_the_keys() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render_tall(&app(&herdr, &ledger, now), now);
        assert_eq!(
            lines(&terminal),
            [
                "╭ loopherd ────────────────────────────────────────────────────────────╮",
                "│ ⚑ 0 questions · 1 blocked — b blocked                                │",
                "│╭ prs ───────────────────────────────────────────────────────────────╮│",
                "││   NAME  STATUS            PR  BRANCH  PANE                         ││",
                "││ ⚠ b     blocked               -       w1:tb/w1:pb                  ││",
                "││ ⠋ a     working               -       w1:ta/w1:pa                  ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ b ─────────────────────────────────────────────────────────────────╮│",
                "││ blocked                                                            ││",
                "││ worker                                                             ││",
                "││ worktree /nonexistent/wt-b                                         ││",
                "││ pane w1:tb/w1:pb                                                   ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ ungrouped ─────────────────────────────────────────────────────────╮│",
                "││   NAME  STATUS            PR  BRANCH  PANE                         ││",
                "││ ○ c     idle                  -       w1:tc/w1:pc                  ││",
                "││ ✕ old   gone                  -       w1:pold                      ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ +1 stray (live in herdr, not in loopherd's ledger) ────────────────╮│",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│                                                                      │",
                "│                                                                      │",
                "│                                                                      │",
                "│ gone: no live agent matches it; `loopherd revive` can bring it back  │",
                "│╭────────────────────────────────────────────────────────────────────╮│",
                "││                                                                    ││",
                "││                                                                    ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│ q quit  ↑↓/jk select  enter focus  t theme  x strays: off  a all: off│",
                "╰──────────────────────────────────────────────────────────────────────╯",
            ]
        );
        assert!(dimmed(&terminal, "old   gone"));
        assert!(!dimmed(&terminal, "c     idle"));
    }

    #[test]
    fn a_members_running_subagents_are_dim_rows_under_it_that_selection_skips() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let meta = mail.path().join("agent-a1.meta.json");
        std::fs::write(&meta, r#"{"description": "Review PR 325 round 1"}"#).unwrap();
        let started = |ago: u64| {
            report::Entry::new(SystemTime::now() - Duration::from_secs(ago), Body::Moved {}).at
        };
        let reviewer = report::Subagent {
            id: "a1".into(),
            agent_type: "reviewer".into(),
            description: None,
            session: Some("sess-a".into()),
            meta: Some(meta),
        };
        let scout = report::Subagent {
            id: "a2".into(),
            agent_type: "scout".into(),
            meta: None,
            ..reviewer.clone()
        };
        post_at(
            mail.path(),
            "a",
            &started(270),
            Body::SubagentStart(reviewer),
        );
        post_at(mail.path(), "a", &started(150), Body::SubagentStart(scout));

        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_tall(&app, now);

        let rows = text(&terminal);
        let a = rows.iter().position(|r| r.starts_with("⠋ a ")).unwrap();
        assert_eq!(
            rows[a + 1..a + 3],
            ["↳ reviewer  Review PR 325 round 1  4m", "↳ scout  2m"]
        );
        assert!(rows[a + 3].starts_with('╰'), "{rows:#?}");
        assert!(dimmed(&terminal, "↳ reviewer"));

        app.press(KeyCode::Down, now);
        assert!(selected(&render_tall(&app, now)).starts_with("⠋ a "));
        app.press(KeyCode::Down, now);
        assert!(selected(&render_tall(&app, now)).starts_with("○ c "));
    }

    #[test]
    fn a_members_pr_is_the_first_link_in_its_newest_linked_done_in_a_column_before_branch() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("https://github.com/o/r/pull/9 old"));
        post(
            mail.path(),
            "b",
            done(
                "Opened https://github.com/o/r/pull/630 (stacked on https://github.com/o/r/pull/600).",
            ),
        );
        post(mail.path(), "b", done("fixed the blockers"));
        post(mail.path(), "a", done("no link here"));

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let rows = text(&render_tall(&app, now));

        let row = |start: &str| rows.iter().find(|r| r.starts_with(start)).unwrap();
        assert!(row("NAME").contains("PR    BRANCH  PANE"), "{rows:#?}");
        assert!(
            row("⚠ b").ends_with("#630  -       w1:tb/w1:pb"),
            "{rows:#?}"
        );
        assert!(
            row("⠋ a").ends_with("      -       w1:ta/w1:pa"),
            "{rows:#?}"
        );
        assert!(
            row("○ c").ends_with("      -       w1:tc/w1:pc"),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_name_fed_again_shows_no_pr_until_its_current_run_links_one() {
        let (herdr, mut ledger, now) = (herdr(), ledger(), Instant::now());
        ledger.0.get_mut("b").unwrap().created = "2026-11-02T00:00:00Z".into();
        let mail = quiet_mail(&ledger);
        let earlier = done("https://github.com/o/r/pull/900");
        post_at(mail.path(), "b", "2026-11-01T09:00:00Z", earlier);
        let start = Body::Start { resumed: false };
        post_at(mail.path(), "b", "2026-11-02T00:00:01Z", start);
        let current = done("nothing to change");
        post_at(mail.path(), "b", "2026-11-02T09:00:00Z", current);

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 24);

        let rows = text(&terminal);
        let row = rows.iter().find(|r| r.starts_with("⚠ b")).unwrap();
        assert!(!row.contains("#900"), "{rows:#?}");
        let detail = pane_text(&terminal, "b");
        assert!(!detail.iter().any(|l| l.contains("900")), "{detail:#?}");
    }

    #[test]
    fn a_resumed_run_keeps_the_pr_it_linked_before_the_resume() {
        let (herdr, mut ledger, now) = (herdr(), ledger(), Instant::now());
        ledger.0.get_mut("b").unwrap().created = "2026-11-02T00:00:00Z".into();
        let mail = quiet_mail(&ledger);
        let linked = done("https://github.com/o/r/pull/900");
        post_at(mail.path(), "b", "2026-11-02T09:00:00Z", linked);
        let resume = Body::Start { resumed: true };
        post_at(mail.path(), "b", "2026-11-02T10:00:00Z", resume);
        let unlinked = done("fixed the blockers");
        post_at(mail.path(), "b", "2026-11-02T11:00:00Z", unlinked);

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let rows = text(&render_tall(&app, now));

        let row = rows.iter().find(|r| r.starts_with("⚠ b")).unwrap();
        assert!(row.contains("#900"), "{rows:#?}");
    }

    #[test]
    fn the_detail_shows_the_members_worktree_and_its_prs_url_underlined() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(
            mail.path(),
            "b",
            done("opened (https://github.com/o/r/pull/630)"),
        );

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 24);

        let shown = pane_text(&terminal, "b");
        assert_eq!(
            shown[2..5],
            [
                "worktree /nonexistent/wt-b",
                "pr https://github.com/o/r/pull/630",
                "pane w1:tb/w1:pb"
            ],
            "{shown:#?}"
        );
        let (x, y) = pos(&terminal, "pr https://");
        let underlined = |x| {
            cell(&terminal, (x, y))
                .modifier
                .contains(Modifier::UNDERLINED)
        };
        assert!(!underlined(x));
        assert!((x + 3..x + 3 + 31).all(underlined));
    }

    #[test]
    fn a_blocked_members_detail_shows_its_recorded_reason_under_its_status() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        herdr.set_screen("w1:pb", "Do you want to proceed?\n");
        let reason = "permission: Bash rm wt/.claude/settings.local.json";
        record_block(mail.path(), "b", reason);

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");

        assert_eq!(shown[1], reason, "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains("proceed")), "{shown:#?}");
    }

    fn record_block(mail: &std::path::Path, name: &str, reason: &str) {
        let mailboxes = FileMailboxes::at(mail);
        crate::pane_event::note_block_reason(&mailboxes, name, reason, SystemTime::now()).unwrap();
        crate::pane_event::record_blocked(&mailboxes, name, SystemTime::now()).unwrap();
    }

    #[test]
    fn a_working_members_detail_shows_no_reason_its_block_left_recorded() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let reason = "permission: Bash rm wt/.claude/settings.local.json";
        record_block(mail.path(), "a", reason);

        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        app.press(KeyCode::Down, now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "a");

        assert_eq!(shown[0], "working", "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains(reason)), "{shown:#?}");
    }

    #[test]
    fn a_blocked_members_detail_shows_no_reason_of_an_earlier_block_a_later_request_followed() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        herdr.set_screen("w1:pb", "Do you want to proceed?\n");
        record_block(mail.path(), "b", "permission: Bash rm a");
        let mailboxes = FileMailboxes::at(mail.path());
        crate::pane_event::note_block_reason(
            &mailboxes,
            "b",
            "permission: Bash rm b",
            SystemTime::now(),
        )
        .unwrap();

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");

        assert!(!shown.iter().any(|l| l.contains("rm a")), "{shown:#?}");
        assert!(shown.iter().any(|l| l.contains("proceed")), "{shown:#?}");
    }

    #[test]
    fn a_blocked_members_detail_without_a_reason_shows_its_panes_last_lines() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let screen: String = (1..=9).map(|n| format!("line {n}\n")).collect();
        herdr.set_screen(
            "w1:pb",
            &format!("{screen}Do you trust this folder?\n\n\n\n"),
        );

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");

        assert_eq!(
            shown[1..6],
            [
                "line 6",
                "line 7",
                "line 8",
                "line 9",
                "Do you trust this folder?"
            ],
            "{shown:#?}"
        );
    }

    #[test]
    fn a_leads_reviewer_names_the_member_whose_pr_it_reviews_and_marks_its_reviewer_running() {
        let mut ledger = ledger();
        let mut lead = entry("lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        ledger.0.insert("d".into(), entry("d", Some("prs")));
        let herdr = herdr()
            .with_raw_agent(agent(Some("lead"), "w1:plead", AgentStatus::Idle))
            .with_raw_agent(agent(Some("d"), "w1:pd", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("https://github.com/o/r/pull/630"));
        post(mail.path(), "c", done("https://github.com/o/r/pull/12"));
        let reviewer = |id: &str, description: &str| {
            Body::SubagentStart(report::Subagent {
                id: id.into(),
                agent_type: "reviewer".into(),
                description: Some(description.into()),
                session: Some("sess-lead".into()),
                meta: None,
            })
        };
        post(
            mail.path(),
            "lead",
            reviewer("r1", "Review pr #630 round 1"),
        );
        post(mail.path(), "lead", reviewer("r2", "Review PR 12"));
        post(mail.path(), "lead", reviewer("r3", "Review PR 77"));
        post(mail.path(), "lead", reviewer("r4", "Recheck (PR#630)"));
        post(mail.path(), "lead", reviewer("r5", "Review PR 5"));
        post(mail.path(), "a", done("https://github.com/o/r/pull/5"));
        post(mail.path(), "d", done("https://github.com/o/r/pull/5"));

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let rows = text(&render_at(&app, now, 120, 30));

        let row = |start: &str| {
            rows.iter()
                .find(|r| r.starts_with(start))
                .unwrap_or_else(|| panic!("{start} in {rows:#?}"))
        };
        assert!(
            row("↳ reviewer  Review pr #630")
                .starts_with("↳ reviewer  Review pr #630 round 1 → b  0s"),
            "{rows:#?}"
        );
        assert!(
            row("↳ reviewer  Review PR 12").starts_with("↳ reviewer  Review PR 12  0s"),
            "c is in another herd: {rows:#?}"
        );
        assert!(
            row("↳ reviewer  Review PR 77").starts_with("↳ reviewer  Review PR 77  0s"),
            "{rows:#?}"
        );
        assert!(
            row("↳ reviewer  Recheck").starts_with("↳ reviewer  Recheck (PR#630) → b  0s"),
            "{rows:#?}"
        );
        assert!(
            row("↳ reviewer  Review PR 5 ").starts_with("↳ reviewer  Review PR 5  0s"),
            "two members share PR 5: {rows:#?}"
        );
        assert!(!row("⠋ a").contains("reviewer running"), "{rows:#?}");
        assert!(
            row("⚠ b").contains(" blocked · reviewer running "),
            "{rows:#?}"
        );
        assert!(row("✓ c").contains(" in review "), "{rows:#?}");
        assert!(!row("✓ c").contains("reviewer running"), "{rows:#?}");
    }

    #[test]
    fn a_leads_done_quoting_a_workers_pr_leaves_the_pr_and_its_reviewer_to_the_worker() {
        let mut ledger = ledger();
        let mut lead = entry("lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let herdr = herdr().with_raw_agent(agent(Some("lead"), "w1:plead", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", done("https://github.com/o/r/pull/630"));
        post(
            mail.path(),
            "lead",
            done("a's https://github.com/o/r/pull/630 is ready"),
        );
        post(
            mail.path(),
            "lead",
            Body::SubagentStart(report::Subagent {
                id: "r1".into(),
                agent_type: "reviewer".into(),
                description: Some("Review PR 630".into()),
                session: Some("sess-lead".into()),
                meta: None,
            }),
        );

        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 30);
        let rows = text(&terminal);

        let row = |start: &str| {
            rows.iter()
                .find(|r| r.starts_with(start))
                .unwrap_or_else(|| panic!("{start} in {rows:#?}"))
        };
        assert!(
            row("↳ reviewer").starts_with("↳ reviewer  Review PR 630 → a  0s"),
            "{rows:#?}"
        );
        assert!(row("⠋ a").contains(" · reviewer running "), "{rows:#?}");
        assert!(row("⠋ a").contains("#630"), "{rows:#?}");
        assert!(!row("○ lead").contains("#630"), "{rows:#?}");
        while !selected(&render_at(&app, now, 120, 30)).starts_with("○ lead") {
            app.press(KeyCode::Down, now);
        }
        let shown = pane_text(&render_at(&app, now, 120, 30), "lead");
        assert!(!shown.iter().any(|l| l.starts_with("pr ")), "{shown:#?}");
    }

    #[test]
    fn a_pr_a_fed_again_name_linked_in_an_earlier_run_leaves_its_reviewer_to_the_current_linker() {
        let mut ledger = ledger();
        let mut lead = entry("lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        ledger.0.get_mut("b").unwrap().created = "2026-11-02T00:00:00Z".into();
        let herdr = herdr().with_raw_agent(agent(Some("lead"), "w1:plead", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        let link = || done("https://github.com/o/r/pull/900");
        post_at(mail.path(), "b", "2026-11-01T09:00:00Z", link());
        let start = Body::Start { resumed: false };
        post_at(mail.path(), "b", "2026-11-02T00:00:01Z", start);
        post(mail.path(), "a", link());
        post(
            mail.path(),
            "lead",
            Body::SubagentStart(report::Subagent {
                id: "r1".into(),
                agent_type: "reviewer".into(),
                description: Some("Review PR 900".into()),
                session: Some("sess-lead".into()),
                meta: None,
            }),
        );

        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let rows = text(&render_at(&app, now, 120, 30));

        let row = |start: &str| {
            rows.iter()
                .find(|r| r.starts_with(start))
                .unwrap_or_else(|| panic!("{start} in {rows:#?}"))
        };
        assert!(
            row("↳ reviewer").starts_with("↳ reviewer  Review PR 900 → a  0s"),
            "{rows:#?}"
        );
        assert!(row("⠋ a").contains(" · reviewer running "), "{rows:#?}");
        assert!(!row("⚠ b").contains("reviewer running"), "{rows:#?}");
    }

    #[test]
    fn a_reviewers_sub_row_and_its_members_mark_go_once_its_subagent_stop_lands() {
        let mut ledger = ledger();
        let mut lead = entry("lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let herdr = herdr().with_raw_agent(agent(Some("lead"), "w1:plead", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", done("https://github.com/o/r/pull/630"));
        let reviewer = report::Subagent {
            id: "r1".into(),
            agent_type: "reviewer".into(),
            description: Some("Review PR 630".into()),
            session: Some("sess-lead".into()),
            meta: None,
        };
        post(mail.path(), "lead", Body::SubagentStart(reviewer.clone()));
        let rows = |mail: &std::path::Path| {
            text(&render_at(
                &app_with_mail(&herdr, &ledger, mail, now),
                now,
                120,
                30,
            ))
        };
        let running = rows(mail.path());
        assert!(
            running.iter().any(|r| r.contains("Review PR 630 → a")),
            "{running:#?}"
        );

        post(mail.path(), "lead", Body::SubagentStop(reviewer));
        let stopped = rows(mail.path());

        assert!(!stopped.iter().any(|r| r.contains("→ a")), "{stopped:#?}");
        assert!(
            !stopped.iter().any(|r| r.contains("reviewer running")),
            "{stopped:#?}"
        );
    }

    #[test]
    fn the_window_has_a_rounded_purple_border_titled_loopherd_in_bold() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render(&app(&herdr, &ledger, now), now);
        for corner in [(0, 0), (71, 0), (0, 23), (71, 23)] {
            assert_eq!(cell(&terminal, corner).fg, PURPLE, "{corner:?}");
        }
        assert_eq!(cell(&terminal, (0, 0)).symbol(), "╭");
        assert_eq!(cell(&terminal, (71, 23)).symbol(), "╯");
        assert!(lines(&terminal)[0].starts_with("╭ loopherd ─"));
        assert!(cell(&terminal, (2, 0)).modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn the_title_runs_letter_by_letter_from_purple_to_orange_or_plain_bold_without_color() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let cases = [
            (Some("truecolor"), false, PURPLE, Color::Rgb(255, 80, 0)),
            (None, false, Color::Indexed(93), Color::Indexed(202)),
            (Some("truecolor"), true, Color::Reset, Color::Reset),
        ];
        for (colorterm, no_color, first, last) in cases {
            let theme = purple_orange(colorterm, no_color);
            let terminal = render(&themed(theme, &herdr, &ledger, now), now);
            let case = format!("{colorterm:?} {no_color:?}");
            let (l, d) = (cell(&terminal, (2, 0)), cell(&terminal, (9, 0)));
            assert_eq!((l.symbol(), d.symbol()), ("l", "d"), "{case}");
            assert_eq!((l.fg, d.fg), (first, last), "{case}");
            assert!(l.modifier.contains(Modifier::BOLD), "{case}");
            assert!(d.modifier.contains(Modifier::BOLD), "{case}");
        }
    }

    /// A ledger with only a retired entry, and herdr with only a stray.
    fn quiet() -> (FakeHerdr, MemLedger) {
        let mut retired = entry("done-1", Some("old-herd"));
        retired.retired = true;
        let mut ledger = MemLedger::default();
        ledger.0.insert(retired.name.clone(), retired);
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            None,
            "w2:p7",
            AgentStatus::Idle,
        ));
        (herdr, ledger)
    }

    const SHEEP: [&str; 4] = [
        " ▄█▄█▄█▄█▄",
        "▐█████████▌",
        " ▀█████████▄▄",
        "  ▌▐    ▌▐▓o▌",
    ];

    #[test]
    fn with_no_members_shown_a_sheep_grazes_over_the_herd_is_quiet() {
        let (herdr, ledger) = quiet();
        let now = Instant::now();
        let terminal = render(&app(&herdr, &ledger, now), now);
        let shown = lines(&terminal);
        let (_, top) = pos(&terminal, SHEEP[0]);
        for (i, row) in SHEEP.iter().enumerate() {
            assert!(shown[top as usize + i].contains(row), "{shown:#?}");
        }
        assert_eq!(at(&terminal, "█").fg, Color::Rgb(255, 255, 255));
        let (x, y) = pos(&terminal, "the herd is quiet");
        assert_eq!(y, top + 5, "{shown:#?}");
        assert!(x.abs_diff(72 - x - 17) <= 1, "centered: {shown:#?}");
        assert_eq!(cell(&terminal, (x, y)).fg, GREY_VIOLET);
    }

    #[test]
    fn a_shown_member_or_stray_sends_the_sheep_away() {
        let now = Instant::now();
        let (herdr, ledger) = (herdr(), ledger());
        let busy = render(&app(&herdr, &ledger, now), now);
        assert!(!text(&busy).iter().any(|l| l.contains("the herd is quiet")));
        let (herdr, ledger) = quiet();
        for key in ['a', 'x'] {
            let mut app = app(&herdr, &ledger, now);
            press(&mut app, &[KeyCode::Char(key)], &herdr, &ledger);
            let shown = text(&render(&app, now));
            assert!(
                !shown.iter().any(|l| l.contains("the herd is quiet")),
                "{key}: {shown:#?}"
            );
            assert!(
                !shown.iter().any(|l| l.contains("▄█▄")),
                "{key}: {shown:#?}"
            );
        }
    }

    #[test]
    fn under_10_rows_of_body_the_sheep_leaves_only_the_line() {
        let (herdr, ledger) = quiet();
        let now = Instant::now();
        let terminal = render_at(&app(&herdr, &ledger, now), now, 72, 13);
        let shown = text(&terminal);
        assert!(shown.iter().any(|l| l == "the herd is quiet"), "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains("▄█▄")), "{shown:#?}");
    }

    /// Herd files for `herds`, each led by an idle `<herd>-lead`, pausing those marked.
    fn led_herds(herds: &[(&str, bool)]) -> (tempfile::TempDir, FakeHerdr, MemLedger) {
        let files: Vec<(&str, &str)> = herds.iter().map(|(h, _)| (*h, "repo = \"/r\"\n")).collect();
        let root = config_dir(&files, None);
        std::fs::create_dir(root.path().join("paused")).unwrap();
        let mut herdr = FakeHerdr::new(&[("w1", "main")]);
        let mut ledger = MemLedger::default();
        for (herd, paused) in herds {
            if *paused {
                let pause = r#"{"since": "2026-11-05T09:00:00Z"}"#;
                std::fs::write(root.path().join(format!("paused/{herd}")), pause).unwrap();
            }
            let mut lead = entry(&format!("{herd}-lead"), Some(herd));
            lead.role = Some(crate::ledger::Role::Lead);
            herdr = herdr.with_raw_agent(agent(Some(&lead.name), &lead.pane_id, AgentStatus::Idle));
            ledger.0.insert(lead.name.clone(), lead);
        }
        (root, herdr, ledger)
    }

    fn shows_paused(terminal: &Terminal<TestBackend>) -> bool {
        text(terminal)
            .iter()
            .any(|l| l.contains("the herd is paused") || l.contains("▄█▄"))
    }

    #[test]
    fn a_paused_herd_whose_lead_is_idle_or_done_grazes_a_sheep_over_the_herd_is_paused() {
        for status in [AgentStatus::Idle, AgentStatus::Done] {
            let (root, herdr, ledger) = led_herds(&[("prs", true)]);
            herdr.set_status("prs-lead", status);
            let now = Instant::now();

            let terminal = render_at(&app_in(root.path(), &herdr, &ledger, now), now, 72, 36);

            let shown = lines(&terminal);
            let (_, lead_row) = pos(&terminal, "prs-lead");
            let (_, top) = pos(&terminal, SHEEP[0]);
            assert!(top > lead_row + 1, "{status:?}: {shown:#?}");
            for (i, row) in SHEEP.iter().enumerate() {
                assert!(shown[top as usize + i].contains(row), "{shown:#?}");
            }
            let (x, y) = pos(&terminal, "the herd is paused");
            assert_eq!(y, top + 5, "{shown:#?}");
            assert!(x.abs_diff(72 - x - 18) <= 1, "centered: {shown:#?}");
            assert!(!shown.iter().any(|l| l.contains("the herd is quiet")));
        }
    }

    #[test]
    fn a_paused_herd_whose_lead_is_blocked_on_a_question_shows_no_sheep() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "prs-lead", question("merge it?"));
        let app = app_in_with_mail(root.path(), &herdr, &ledger, mail.path(), now);
        assert!(!shows_paused(&render_at(&app, now, 72, 36)));
    }

    #[test]
    fn a_paused_herd_whose_lead_is_working_shows_no_sheep() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        herdr.set_status("prs-lead", AgentStatus::Working);
        let now = Instant::now();

        let terminal = render_at(&app_in(root.path(), &herdr, &ledger, now), now, 72, 36);

        assert!(!shows_paused(&terminal), "{:#?}", lines(&terminal));
    }

    #[test]
    fn a_paused_herd_with_an_open_worker_shows_no_sheep() {
        let (root, herdr, mut ledger) = led_herds(&[("prs", true)]);
        let worker = entry("prs-1", Some("prs"));
        let herdr = herdr.with_raw_agent(agent(Some("prs-1"), &worker.pane_id, AgentStatus::Idle));
        ledger.0.insert(worker.name.clone(), worker);
        let now = Instant::now();

        let terminal = render_at(&app_in(root.path(), &herdr, &ledger, now), now, 72, 36);

        assert!(!shows_paused(&terminal), "{:#?}", lines(&terminal));
    }

    #[test]
    fn of_two_herds_with_idle_leads_only_one_paused_shows_no_sheep() {
        let (root, herdr, ledger) = led_herds(&[("prs", true), ("docs", false)]);
        let now = Instant::now();

        let terminal = render_at(&app_in(root.path(), &herdr, &ledger, now), now, 72, 36);

        assert!(!shows_paused(&terminal), "{:#?}", lines(&terminal));
    }

    #[test]
    fn a_listed_stray_sends_the_paused_herds_sheep_away() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        let herdr = herdr.with_raw_agent(agent(None, "w2:p7", AgentStatus::Idle));
        let now = Instant::now();
        let mut app = app_in(root.path(), &herdr, &ledger, now);
        let mail = quiet_mail(&ledger);

        let request = app.press(KeyCode::Char('x'), now).expect("x rereads");
        app.apply(
            serve_under(root.path(), mail.path(), request, &herdr, &ledger),
            now,
        )
        .unwrap();

        let terminal = render_at(&app, now, 72, 36);
        assert!(text(&terminal).iter().any(|l| l.contains("w2:p7")));
        assert!(!shows_paused(&terminal), "{:#?}", lines(&terminal));
    }

    #[test]
    fn on_short_terminals_the_paused_line_keeps_a_row_under_the_leads_detail() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        let now = Instant::now();
        let app = app_in(root.path(), &herdr, &ledger, now);
        for (width, height) in [(80, 20), (80, 18), (80, 16), (80, 12), (120, 11), (120, 10)] {
            let shown = text(&render_at(&app, now, width, height));
            for wanted in ["the herd is paused", "prs-lead (lead)"] {
                assert!(
                    shown.iter().any(|l| l.contains(wanted)),
                    "{wanted} at {width}x{height}: {shown:#?}"
                );
            }
        }
    }

    /// The view of a paused herd's idle lead and `other`, retired rows listed.
    fn paused_with_all_shown(other: AgentRecord) -> Terminal<TestBackend> {
        let (root, herdr, mut ledger) = led_herds(&[("prs", true)]);
        let name = other.name.clone();
        ledger.0.insert(name.clone(), other);
        let now = Instant::now();
        let mut app = app_in(root.path(), &herdr, &ledger, now);
        let mail = quiet_mail(&ledger);
        let request = app.press(KeyCode::Char('a'), now).expect("a rereads");
        app.apply(
            serve_under(root.path(), mail.path(), request, &herdr, &ledger),
            now,
        )
        .unwrap();
        let terminal = render_at(&app, now, 72, 40);
        assert!(text(&terminal).iter().any(|l| l.contains(&name)));
        terminal
    }

    #[test]
    fn retired_rows_leave_the_paused_herds_sheep_grazing() {
        for herd in ["prs", "old-herd"] {
            let mut retired = entry("done-1", Some(herd));
            retired.retired = true;

            let terminal = paused_with_all_shown(retired);

            pos(&terminal, SHEEP[0]);
            pos(&terminal, "the herd is paused");
        }
    }

    #[test]
    fn a_gone_worker_sends_the_paused_herds_sheep_away() {
        let terminal = paused_with_all_shown(entry("prs-1", Some("prs")));

        assert!(text(&terminal).iter().any(|l| l.contains("gone")));
        assert!(!shows_paused(&terminal), "{:#?}", lines(&terminal));
    }

    #[test]
    fn under_10_rows_of_body_the_paused_herd_shows_only_its_line() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        let now = Instant::now();

        let terminal = render_at(&app_in(root.path(), &herdr, &ledger, now), now, 120, 13);

        let shown = text(&terminal);
        assert!(
            shown.iter().any(|l| l.contains("the herd is paused")),
            "{shown:#?}"
        );
        assert!(!shown.iter().any(|l| l.contains("▄█▄")), "{shown:#?}");
    }

    #[test]
    fn under_the_leads_detail_the_paused_line_shows_and_the_sheep_only_whole() {
        let (root, herdr, ledger) = led_herds(&[("prs", true)]);
        let now = Instant::now();
        let app = app_in(root.path(), &herdr, &ledger, now);
        for (width, height) in [(80, 24), (120, 15), (120, 19), (120, 20)] {
            let shown = text(&render_at(&app, now, width, height));
            assert!(
                shown.iter().any(|l| l.contains("the herd is paused")),
                "{width}x{height}: {shown:#?}"
            );
        }
        for width in [72, 80, 120] {
            for height in 13..=36 {
                let shown = text(&render_at(&app, now, width, height));
                let rows = SHEEP
                    .iter()
                    .filter(|r| shown.iter().any(|l| l.contains(r.trim())));
                assert!(
                    [0, SHEEP.len()].contains(&rows.count()),
                    "{width}x{height}: {shown:#?}"
                );
            }
        }
    }

    #[test]
    fn each_member_row_leads_with_a_glyph_colored_by_its_status() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        herdr.set_status("c", AgentStatus::Done);
        let mut app = app(&herdr, &ledger, now);
        press(
            &mut app,
            &[KeyCode::Char('x'), KeyCode::Char('a')],
            &herdr,
            &ledger,
        );
        // Off the members, so no glyph takes the selection's colors.
        press(&mut app, &[KeyCode::Down; 10], &herdr, &ledger);
        let terminal = render_tall(&app, now);
        assert!(selected(&terminal).starts_with("w2:p7"));
        let shown = |name| {
            let c = glyph(&terminal, name);
            (
                c.symbol().to_string(),
                c.fg,
                c.modifier.contains(Modifier::DIM),
            )
        };
        assert_eq!(shown("a"), ("⠋".into(), ORANGE, false));
        assert_eq!(shown("b"), ("⚠".into(), Color::Yellow, false));
        assert_eq!(shown("c"), ("✓".into(), SOFT_VIOLET, false));
        assert_eq!(shown("old"), ("✕".into(), Color::Red, false));
        assert_eq!(shown("done-1"), ("·".into(), Color::Reset, true));
        herdr.set_status("c", AgentStatus::Idle);
        refresh(&mut app, &herdr, &ledger, now);
        let terminal = render_tall(&app, now);
        assert_eq!(glyph(&terminal, "c").symbol(), "○");
        assert_eq!(glyph(&terminal, "c").fg, SOFT_VIOLET);
    }

    #[test]
    fn a_member_blocked_at_claudes_trust_dialog_reads_stopped_at_trust_dialog() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        herdr.set_screen("w1:pb", " \u{276f} No, exit\n   Yes, I trust this folder\n");
        let mail = quiet_mail(&ledger);
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        press(&mut app, &[KeyCode::Down; 10], &herdr, &ledger);

        let shown = lines(&render_at(&app, now, 120, 30));

        let b = shown.iter().find(|l| l.contains("w1:pb")).unwrap();
        let b = b.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(b.contains("⚠ b stopped at trust dialog -"), "{shown:#?}");
    }

    #[test]
    fn a_worker_that_reported_done_since_its_start_reads_in_review_where_done_would_sit() {
        let mut ledger = ledger();
        for name in ["d", "e"] {
            let e = entry(name, Some("prs"));
            ledger.0.insert(e.name.clone(), e);
        }
        let herdr = herdr()
            .with_raw_agent(agent(Some("d"), "w1:pd", AgentStatus::Idle))
            .with_raw_agent(agent(Some("e"), "w1:pe", AgentStatus::Idle));
        let now = Instant::now();
        let mail = quiet_mail(&ledger);
        post(mail.path(), "d", done("PR #9 open"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        // Off the members, so no glyph takes the selection's colors.
        press(&mut app, &[KeyCode::Down; 10], &herdr, &ledger);

        let terminal = render_at(&app, now, 120, 30);
        let shown = lines(&terminal);
        let at = |name: &str| {
            let pane = format!("w1:p{name}");
            let row = shown.iter().position(|l| l.contains(&pane));
            row.unwrap_or_else(|| panic!("{name} in {shown:#?}"))
        };
        let row = |name: &str| {
            shown[at(name)]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        assert!(row("d").contains("✓ d in review -"), "{shown:#?}");
        assert!(row("e").contains("○ e idle -"), "{shown:#?}");
        assert!(row("b").contains("⚠ b blocked -"), "{shown:#?}");
        assert!(at("b") < at("d") && at("d") < at("e") && at("e") < at("a"));
        assert_eq!(glyph(&terminal, "d").fg, SOFT_VIOLET);

        herdr.set_status("d", AgentStatus::Working);
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        let shown = lines(&render_at(&app, now, 120, 30));
        let d = shown.iter().find(|l| l.contains(" d ")).unwrap();
        assert!(d.contains(" d     working "), "{shown:#?}");
    }

    #[test]
    fn the_working_spinner_advances_each_tick() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let app = app(&herdr, &ledger, now);
        let frames: Vec<String> = (0..3)
            .map(|i| {
                let c = glyph(&render(&app, now + TICK * i), "a");
                assert_eq!(c.fg, ORANGE);
                c.symbol().to_string()
            })
            .collect();
        assert_eq!(frames, ["⠋", "⠙", "⠹"]);
    }

    #[test]
    fn column_headings_are_bold_grey_violet_aligned_and_never_selected() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        let terminal = render(&app, now);
        let heading = at(&terminal, "NAME");
        assert_eq!(heading.fg, GREY_VIOLET);
        assert!(heading.modifier.contains(Modifier::BOLD));
        for (heading, cell) in [
            ("NAME", "b     blocked"),
            ("STATUS", "blocked"),
            ("PR", "    -"),
            ("BRANCH", "-       w1:tb"),
            ("PANE", "w1:tb"),
        ] {
            assert_eq!(
                pos(&terminal, heading).0,
                pos(&terminal, cell).0,
                "{heading}"
            );
        }
        press(&mut app, &[KeyCode::Up], &herdr, &ledger);
        assert!(selected(&render(&app, now)).starts_with("⚠ b "));
        press(&mut app, &[KeyCode::Down; 2], &herdr, &ledger);
        assert!(selected(&render(&app, now)).starts_with("○ c "));
    }

    #[test]
    fn the_selected_row_is_near_black_on_orange_across_its_box_without_a_marker() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render(&app(&herdr, &ledger, now), now);
        let (_, y) = pos(&terminal, "b     blocked");
        for x in 2..70 {
            assert_eq!(cell(&terminal, (x, y)).bg, ORANGE, "x {x}");
        }
        assert_eq!(at(&terminal, "b     blocked").fg, NEAR_BLACK);
        assert_eq!(cell(&terminal, (70, y)).bg, Color::Reset);
        assert!(!lines(&terminal).concat().contains('›'));
    }

    #[test]
    fn the_footer_shows_keys_in_light_orange_labels_in_grey_violet_and_on_off() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        let terminal = render(&app, now);
        for key in ["q quit", "↑↓/jk select", "enter focus", "x strays", "a all"] {
            assert_eq!(at(&terminal, key).fg, LIGHT_ORANGE, "{key}");
        }
        for label in ["quit", "select", "focus", "strays:", "all:"] {
            assert_eq!(at(&terminal, label).fg, GREY_VIOLET, "{label}");
        }
        let (x, y) = pos(&terminal, "strays: on");
        assert_eq!(cell(&terminal, (x + 8, y)).fg, ORANGE);
        let (x, y) = pos(&terminal, "all: off");
        assert!(cell(&terminal, (x + 5, y)).modifier.contains(Modifier::DIM));
    }

    #[test]
    fn t_cycles_the_theme_redrawing_at_once_and_asks_to_save_each() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        let cases = [
            (Palette::Catppuccin, Color::Rgb(0xcb, 0xa6, 0xf7)),
            (Palette::Herdr, Color::Rgb(180, 142, 173)),
            (Palette::Phosphor, GREEN),
            (Palette::PurpleOrange, PURPLE),
        ];
        let dir = tempfile::tempdir().unwrap();
        let herdrs = dir.path().join("herdr.toml");
        app.herdr_config = Some(herdrs.clone());
        for (palette, border) in cases {
            // Written only now: herdr's config is read when `t` lands on it.
            if palette == Palette::Herdr {
                std::fs::write(&herdrs, "[theme]\nname = \"nord\"\n").unwrap();
            }
            let request = app.press(KeyCode::Char('t'), now);
            assert_eq!(request, Some(Request::SaveTheme(palette)), "{palette:?}");
            assert_eq!(cell(&render(&app, now), (0, 0)).fg, border, "{palette:?}");
        }
    }

    #[test]
    fn the_view_opens_in_phosphor_with_no_saved_theme() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        for text in [None, Some("context_window = 1000000\n")] {
            if let Some(text) = text {
                std::fs::write(&config, text).unwrap();
            }
            let app = opening(Options::default(), truecolor(), &config, None);
            assert_eq!(app.message, None, "{text:?}");
            let terminal = render(&app, Instant::now());
            assert_eq!(cell(&terminal, (0, 0)).fg, GREEN, "{text:?}");
        }
    }

    #[test]
    fn the_view_opens_in_the_saved_theme() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let unpainted = Theme::from_env(Some("truecolor"), false);
        for (saved, border) in [
            ("purple-orange", PURPLE),
            ("catppuccin", Color::Rgb(0xcb, 0xa6, 0xf7)),
        ] {
            std::fs::write(&config, format!("[view]\ntheme = \"{saved}\"\n")).unwrap();
            let mut app = opening(Options::default(), unpainted, &config, None);
            let request = app.tick(now).unwrap();
            app.apply(serve_quiet(request, &herdr, &ledger), now)
                .unwrap();
            let terminal = render(&app, now);
            assert_eq!(cell(&terminal, (0, 0)).fg, border, "{saved}");
        }
    }

    /// The view opened with `view.theme = "herdr"` over a herdr config holding
    /// `herdr_config`, or none.
    fn opened_in_herdrs_theme(herdr_config: Option<&str>) -> (tempfile::TempDir, App) {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[view]\ntheme = \"herdr\"\n").unwrap();
        let herdrs = dir.path().join("herdr.toml");
        if let Some(text) = herdr_config {
            std::fs::write(&herdrs, text).unwrap();
        }
        let app = opening(Options::default(), truecolor(), &config, Some(herdrs));
        (dir, app)
    }

    #[test]
    fn the_herdr_theme_opens_in_the_palette_of_the_theme_herdrs_config_names() {
        let (_dir, app) = opened_in_herdrs_theme(Some("[theme]\nname = \"tokyo-night\"\n"));
        assert_eq!(app.message, None);
        let terminal = render(&app, Instant::now());
        assert_eq!(cell(&terminal, (0, 0)).fg, Color::Rgb(187, 154, 247));
    }

    #[test]
    fn a_custom_accent_in_herdrs_config_overrides_its_themes() {
        let (_dir, app) = opened_in_herdrs_theme(Some(
            "[theme]\nname = \"tokyo-night\"\n[theme.custom]\naccent = \"#f5c2e7\"\n",
        ));
        let terminal = render(&app, Instant::now());
        assert_eq!(cell(&terminal, (0, 0)).fg, Color::Rgb(187, 154, 247));
        assert_eq!(app.theme.title().fg, Some(Color::Rgb(0xf5, 0xc2, 0xe7)));
    }

    #[test]
    fn a_herdr_theme_with_no_palette_opens_phosphor_and_is_named_in_the_notes() {
        let (dir, app) = opened_in_herdrs_theme(Some("[theme]\nname = \"solarised\"\n"));
        let terminal = render_tall(&app, Instant::now());
        assert_eq!(cell(&terminal, (0, 0)).fg, GREEN);
        assert_eq!(
            app.message.as_deref(),
            Some("view.theme: unknown theme \"solarised\" in herdr's config; using phosphor")
        );
        let shown = lines(&terminal).concat();
        assert!(shown.contains("unknown theme \"solarised\""), "{shown}");
        let saved = crate::config::view_theme(&dir.path().join("config.toml"));
        assert_eq!(saved, (Palette::Herdr, None), "the pick is kept");
    }

    #[test]
    fn a_missing_herdr_config_opens_phosphor_and_is_named_in_the_notes() {
        let (dir, app) = opened_in_herdrs_theme(None);
        assert_eq!(app.theme.border().fg, Some(GREEN));
        let message = app.message.unwrap();
        let path = dir.path().join("herdr.toml");
        assert!(
            message.starts_with(&format!("view.theme: herdr's config {}: ", path.display())),
            "{message}"
        );
        assert!(message.ends_with("; using phosphor"), "{message}");
    }

    #[test]
    fn t_onto_a_herdr_theme_that_falls_back_says_so_and_still_saves_herdr() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        app.theme = app.theme.in_palette(Palette::Catppuccin, None).0;
        app.herdr_config = Some("/nonexistent/herdr.toml".into());
        let request = app.press(KeyCode::Char('t'), now);
        assert_eq!(request, Some(Request::SaveTheme(Palette::Herdr)));
        app.apply(Response::SavedTheme(Ok(())), now).unwrap();
        let terminal = render_tall(&app, now);
        assert_eq!(cell(&terminal, (0, 0)).fg, GREEN);
        let shown = lines(&terminal).concat();
        assert!(shown.contains("/nonexistent/herdr.toml"), "{shown}");
        app.press(KeyCode::Char('t'), now);
        assert_eq!(app.theme.palette(), Palette::Phosphor);
        assert_eq!(app.message, None);
    }

    #[test]
    fn an_unknown_saved_theme_opens_phosphor_and_says_so_in_the_notes() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[view]\ntheme = \"solarized\"\n").unwrap();
        let mut app = opening(Options::default(), truecolor(), &config, None);
        let request = app.tick(now).unwrap();
        app.apply(serve_quiet(request, &herdr, &ledger), now)
            .unwrap();
        let terminal = render_tall(&app, now);
        assert_eq!(cell(&terminal, (0, 0)).fg, GREEN);
        let shown = lines(&terminal).concat();
        assert!(
            shown.contains("view.theme: unknown theme \"solarized\""),
            "{shown}"
        );
        assert!(shown.contains("using phosphor"), "{shown}");
    }

    #[test]
    fn a_malformed_layout_says_so_in_the_notes_beside_a_theme_warning() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(
            &config,
            "[view]\ntheme = \"solarized\"\nlayout = \"diagonal\"\n",
        )
        .unwrap();

        let app = opening(Options::default(), truecolor(), &config, None);

        let message = app.message.unwrap();
        assert!(message.contains("using phosphor"), "{message}");
        assert!(
            message.contains("view.layout: unknown layout \"diagonal\""),
            "{message}"
        );
        assert!(message.ends_with("; using side-by-side"), "{message}");
    }

    #[test]
    fn an_unreadable_config_is_noted_once_for_the_theme_and_the_layout() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        std::fs::write(&config, "[view]\nlayout = 3\n").unwrap();

        let app = opening(Options::default(), truecolor(), &config, None);

        assert_eq!(app.theme.border().fg, Some(GREEN));
        let message = app.message.unwrap();
        assert_eq!(
            message.matches(&config.display().to_string()).count(),
            1,
            "{message}"
        );
        assert!(
            message.ends_with("; using phosphor and side-by-side"),
            "{message}"
        );
    }

    #[test]
    fn the_footer_lists_t_for_the_theme() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render(&app(&herdr, &ledger, now), now);
        assert_eq!(at(&terminal, "t theme").fg, LIGHT_ORANGE);
        assert_eq!(at(&terminal, "theme").fg, GREY_VIOLET);
        assert!(pos(&terminal, "t theme").0 < pos(&terminal, "x strays").0);
    }

    #[test]
    fn saving_a_theme_writes_view_theme_to_the_config() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let dirs = Dirs {
            config: config.clone(),
            ..nowhere()
        };
        let response = serve_in(
            Request::SaveTheme(Palette::Catppuccin),
            &herdr(),
            MemAuthority::new(ledger()),
            &dirs,
        );
        assert!(matches!(response, Response::SavedTheme(Ok(()))));
        assert_eq!(
            crate::config::view_theme(&config),
            (Palette::Catppuccin, None)
        );
    }

    #[test]
    fn a_theme_that_cant_be_saved_says_so_in_the_notes() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        app.press(KeyCode::Char('t'), now);
        let failed = Response::SavedTheme(Err(anyhow!("config.toml: permission denied")));
        app.apply(failed, now).unwrap();
        let shown = lines(&render_tall(&app, now)).concat();
        assert!(
            shown.contains("save theme: config.toml: permission denied"),
            "{shown}"
        );
    }

    #[test]
    fn colorterm_picks_truecolor_or_256_colors_and_no_color_drops_color() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let cases = [
            (Some("truecolor"), false, PURPLE, ORANGE),
            (Some("24bit"), false, PURPLE, ORANGE),
            (None, false, Color::Indexed(93), Color::Indexed(208)),
            (Some("256"), false, Color::Indexed(93), Color::Indexed(208)),
            (Some("truecolor"), true, Color::Reset, Color::Reset),
        ];
        for (colorterm, no_color, border, selection) in cases {
            let theme = purple_orange(colorterm, no_color);
            let terminal = render(&themed(theme, &herdr, &ledger, now), now);
            let case = format!("{colorterm:?} {no_color:?}");
            assert_eq!(cell(&terminal, (0, 0)).symbol(), "╭", "{case}");
            assert_eq!(cell(&terminal, (0, 0)).fg, border, "{case}");
            assert_eq!(at(&terminal, "b     blocked").bg, selection, "{case}");
            assert_eq!(glyph(&terminal, "c").symbol(), "○", "{case}");
        }
        let plain = render(
            &themed(Theme::from_env(None, true), &herdr, &ledger, now),
            now,
        );
        let buffer = plain.backend().buffer();
        assert!(
            buffer
                .content
                .iter()
                .all(|c| c.fg == Color::Reset && c.bg == Color::Reset)
        );
        assert!(
            at(&plain, "b     blocked")
                .modifier
                .contains(Modifier::REVERSED)
        );
    }

    /// Presses each key, serving its request synchronously as the reader would.
    fn press(app: &mut App, keys: &[KeyCode], herdr: &FakeHerdr, ledger: &MemLedger) {
        for key in keys {
            if let Some(request) = app.press(*key, Instant::now()) {
                app.apply(serve_quiet(request, herdr, ledger), Instant::now())
                    .unwrap();
            }
        }
    }

    #[test]
    fn x_lists_strays_and_a_shows_retired_entries_each_toggling_back() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(
            &mut app,
            &[KeyCode::Char('x'), KeyCode::Char('a')],
            &herdr,
            &ledger,
        );
        let terminal = render_at(&app, now, 72, 36);
        assert_eq!(
            lines(&terminal)[2..27],
            [
                "│╭ old-herd (retired only) ───────────────────────────────────────────╮│",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ prs ───────────────────────────────────────────────────────────────╮│",
                "││   NAME    STATUS            PR  BRANCH  PANE                       ││",
                "││ ⚠ b       blocked               -       w1:tb/w1:pb                ││",
                "││ ⠋ a       working               -       w1:ta/w1:pa                ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ b ─────────────────────────────────────────────────────────────────╮│",
                "││ blocked                                                            ││",
                "││ worker                                                             ││",
                "││ worktree /nonexistent/wt-b                                         ││",
                "││ pane w1:tb/w1:pb                                                   ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ ungrouped ─────────────────────────────────────────────────────────╮│",
                "││   NAME    STATUS            PR  BRANCH  PANE                       ││",
                "││ ○ c       idle                  -       w1:tc/w1:pc                ││",
                "││ ✕ old     gone                  -       w1:pold                    ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ retired ───────────────────────────────────────────────────────────╮│",
                "││   NAME    STATUS            PR  BRANCH  PANE                       ││",
                "││ · done-1  retired               -       w1:pdone-1                 ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
                "│╭ +1 stray (live in herdr, not in loopherd's ledger) ────────────────╮│",
                "││ w2:p7  /src/elsewhere  poking around                               ││",
                "│╰────────────────────────────────────────────────────────────────────╯│",
            ]
        );
        assert_eq!(
            text(&terminal)[29],
            "gone: no live agent matches it; `loopherd revive` can bring it back"
        );
        assert_eq!(
            text(&terminal)[34],
            "q quit  ↑↓/jk select  enter focus  t theme  x strays: on  a all: on"
        );
        press(
            &mut app,
            &[KeyCode::Char('x'), KeyCode::Char('a')],
            &herdr,
            &ledger,
        );
        assert_eq!(
            lines(&render(&app, now)),
            lines(&render(&self::app(&herdr, &ledger, now), now))
        );
    }

    #[test]
    fn shows_time_in_status_only_for_changes_seen_while_open() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        herdr.set_status("a", AgentStatus::Done);
        refresh(&mut app, &herdr, &ledger, t0 + Duration::from_secs(2));
        let terminal = render(&app, t0 + Duration::from_secs(182));
        assert_eq!(
            text(&terminal)[5],
            "✓ a     done     for 3m       -       w1:ta/w1:pa"
        );
        assert_eq!(
            selected(&terminal),
            "⚠ b     blocked               -       w1:tb/w1:pb"
        );
    }

    #[test]
    fn a_member_long_in_its_status_shows_its_time_light_orange_then_bold_red() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        herdr.set_status("a", AgentStatus::Idle);
        herdr.set_status("b", AgentStatus::Idle);
        let mut app = app(&herdr, &ledger, t0);
        herdr.set_status("a", AgentStatus::Working);
        herdr.set_status("b", AgentStatus::Blocked);
        refresh(&mut app, &herdr, &ledger, t0);
        // Off a and b, so the selection's colors don't cover theirs.
        press(&mut app, &[KeyCode::Down, KeyCode::Down], &herdr, &ledger);
        let minutes = |n: u64| t0 + Duration::from_secs(n * 60);

        // The first cell of `name`'s time in status.
        let time = |terminal: &Terminal<TestBackend>, name: &str| {
            let (x, _) = pos(terminal, "for ");
            cell(terminal, (x, pos(terminal, &format!(" {name} ")).1))
        };
        let bold_red = |c: Cell| (c.fg, c.modifier.contains(Modifier::BOLD)) == (Color::Red, true);

        let fresh = render(&app, minutes(4));
        assert_eq!(time(&fresh, "a").fg, Color::Reset);
        assert_eq!(time(&fresh, "b").fg, Color::Reset);

        let stale = render(&app, minutes(30));
        assert_eq!(time(&stale, "a").fg, LIGHT_ORANGE);
        assert!(!time(&stale, "a").modifier.contains(Modifier::BOLD));
        assert!(bold_red(time(&stale, "b")));

        assert!(bold_red(time(&render(&app, minutes(60)), "a")));
    }

    #[test]
    fn without_color_a_stale_time_is_underlined_and_an_overdue_one_bold() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        herdr.set_status("a", AgentStatus::Idle);
        let mut app = themed(Theme::from_env(None, true), &herdr, &ledger, t0);
        herdr.set_status("a", AgentStatus::Working);
        refresh(&mut app, &herdr, &ledger, t0);
        press(&mut app, &[KeyCode::Down, KeyCode::Down], &herdr, &ledger);

        let stale = render(&app, t0 + Duration::from_secs(30 * 60));
        let overdue = render(&app, t0 + Duration::from_secs(60 * 60));

        assert!(
            at(&stale, "for 30m")
                .modifier
                .contains(Modifier::UNDERLINED)
        );
        assert!(at(&overdue, "for 1h").modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn selection_follows_the_member_when_a_refresh_reorders_rows() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Down], &herdr, &ledger);
        herdr.set_status("a", AgentStatus::Blocked);
        herdr.set_status("b", AgentStatus::Working);
        refresh(&mut app, &herdr, &ledger, now);
        assert!(selected(&render(&app, now)).starts_with("⚠ a "));
    }

    #[test]
    fn j_k_and_arrows_move_the_selection_within_bounds() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        let selected = |app: &App| selected(&render(app, now));
        press(
            &mut app,
            &[KeyCode::Up, KeyCode::Char('k')],
            &herdr,
            &ledger,
        );
        assert!(selected(&app).starts_with("⚠ b "));
        press(
            &mut app,
            &[KeyCode::Char('j'), KeyCode::Down],
            &herdr,
            &ledger,
        );
        assert!(selected(&app).starts_with("○ c "));
        press(&mut app, &[KeyCode::Down; 5], &herdr, &ledger);
        assert!(selected(&app).starts_with("✕ old "));
    }

    #[test]
    fn a_followed_herd_shows_among_this_machines_own_and_enter_only_says_whose_it_is() {
        let (herdr, now) = (herdr(), Instant::now());
        let mut theirs = MemLedger::default();
        let mut far = entry("far", Some("alpha"));
        far.pane_id = "w1:pa".into();
        theirs.0.insert("far".into(), far);
        let mail = quiet_mail(&theirs);
        post(mail.path(), "far", question("which base?"));
        let options = Options::default();
        let theirs = MemAuthority::new(theirs);
        let read = serve_in(Request::Read(options), &herdr, theirs, &dirs(mail.path()));
        let Response::Read(_, Ok(read)) = read else {
            panic!("the followed herd can't be read");
        };
        let read = read.0;
        let mut herds = read.view.herds.clone();
        herds[0].sharing = Some(Tag::followed("desk", "https://desk:7443"));
        herds[0].stale_since = Some("2026-12-19T10:00:00Z".into());
        herds[0].members[0].tab = Some("w1:t1".into());
        let followed = Followed::showing(followed::Snapshot {
            herds,
            mail: Mail::read(&FileMailboxes::at(mail.path()), mail.path(), &read.view),
            problem: Some("followed herds: the authority is down".into()),
            ..Default::default()
        });
        let own = ledger();
        let own_mail = quiet_mail(&own);
        let dirs = Dirs {
            followed: Some(followed.clone()),
            ..dirs(own_mail.path())
        };
        let mut app = App {
            followed: Some(followed),
            ..App::new(options, truecolor())
        };
        let request = app.tick(now).unwrap();
        let response = serve_in(request, &herdr, MemAuthority::new(own.clone()), &dirs);
        app.apply(response, now).unwrap();

        let shown = text(&render_at(&app, now, 110, 50)).join("\n");
        let at = |text: &str| {
            shown
                .find(text)
                .unwrap_or_else(|| panic!("{text}: {shown}"))
        };
        let title = "alpha · followed from desk · stale since 2026-12-19T10:00:00Z";
        assert!(at(title) < at(" prs"), "{shown}");
        assert!(shown.contains("which base?"), "{shown}");
        assert!(
            shown.contains("followed herds: the authority is down"),
            "{shown}"
        );
        let row = selected(&render_at(&app, now, 110, 50));
        assert!(row.contains(" far "), "{row}");
        assert_eq!(app.press(KeyCode::Enter, now), None);
        let shown = text(&render_at(&app, now, 110, 50)).join("\n");
        assert!(
            shown.contains("far's herd is followed from desk, so this view only shows it"),
            "{shown}"
        );
        assert!(!app.panes().contains(&"w1:pfar".to_string()));
    }

    #[test]
    fn a_followed_member_named_as_one_here_keeps_its_own_report_selection_and_time() {
        let now = Instant::now();
        let options = Options::default();
        let mut theirs = MemLedger::default();
        theirs.0.insert("pr-1".into(), entry("pr-1", Some("zulu")));
        let mail = quiet_mail(&theirs);
        post(mail.path(), "pr-1", question("their question?"));
        let theirs = MemAuthority::new(theirs);
        let live = agent(Some("pr-1"), "w1:ppr-1", AgentStatus::Idle);
        let their_herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(live);
        let read = serve_in(
            Request::Read(options),
            &their_herdr,
            theirs,
            &dirs(mail.path()),
        );
        let Response::Read(_, Ok(read)) = read else {
            panic!("the followed herd can't be read");
        };
        let mut herds = read.0.view.herds.clone();
        herds[0].sharing = Some(Tag::followed("desk", "https://desk:7443"));
        let followed = Followed::showing(followed::Snapshot {
            herds,
            mail: Mail::read(&FileMailboxes::at(mail.path()), mail.path(), &read.0.view),
            ..Default::default()
        });
        let mut own = MemLedger::default();
        own.0.insert("pr-1".into(), entry("pr-1", Some("alpha")));
        let own_mail = quiet_mail(&own);
        post(own_mail.path(), "pr-1", question("my own question?"));
        let dirs = Dirs {
            followed: Some(followed.clone()),
            ..dirs(own_mail.path())
        };
        let mut app = App {
            followed: Some(followed),
            ..App::new(options, truecolor())
        };
        let mine = |status| {
            FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
                Some("pr-1"),
                "w1:ppr-1",
                status,
            ))
        };
        let read = |app: &mut App, status, at| {
            app.invalidate();
            let request = app.tick(at).unwrap();
            let authority = MemAuthority::new(own.clone());
            let response = serve_in(request, &mine(status), authority, &dirs);
            app.apply(response, at).unwrap();
        };
        let later = now + Duration::from_secs(10);
        read(&mut app, AgentStatus::Idle, now);
        read(&mut app, AgentStatus::Working, later);

        let much_later = later + Duration::from_secs(7200);
        let shown = |app: &App| text(&render_at(app, much_later, 130, 45)).join("\n");
        let own_row = shown(&app);
        assert_eq!(own_row.matches("for 2h").count(), 2, "{own_row}");
        assert!(own_row.contains("alpha/pr-1 question"), "{own_row}");
        assert!(own_row.contains("zulu/pr-1 question"), "{own_row}");
        assert_eq!(own_row.matches("my own question?").count(), 2, "{own_row}");
        assert_eq!(own_row.matches("their question?").count(), 1, "{own_row}");

        app.press(KeyCode::Down, much_later);
        assert_eq!(app.selected_herd().as_deref(), Some("zulu"));
        let their_row = shown(&app);
        assert_eq!(
            their_row.matches("their question?").count(),
            2,
            "{their_row}"
        );
        read(&mut app, AgentStatus::Working, much_later);
        assert_eq!(app.selected_herd().as_deref(), Some("zulu"));
        assert_eq!(app.press(KeyCode::Enter, much_later), None);
    }

    #[test]
    fn enter_focuses_a_live_members_pane() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Down, KeyCode::Enter], &herdr, &ledger);
        assert_eq!(herdr.focused(), ["w1:pa"]);
    }

    #[test]
    fn enter_on_a_gone_member_focuses_nothing_and_says_why() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Down; 3], &herdr, &ledger);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        assert!(herdr.focused().is_empty());
        assert!(
            text(&render(&app, now))
                .contains(&"old is gone; `loopherd revive` can bring it back".to_string())
        );
    }

    #[test]
    fn enter_with_herdr_unreachable_focuses_nothing_and_keeps_running() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.unreachable = true;
        let now = Instant::now();
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        assert!(herdr.focused().is_empty());
        assert!(!app.quit());
        let terminal = render(&app, now);
        let shown = text(&terminal);
        assert!(
            selected(&terminal).starts_with("? a     unknown"),
            "{shown:?}"
        );
        assert!(
            text(&render_tall(&app, now))
                .iter()
                .any(|l| l.starts_with("╭ strays unknown (herdr unreachable) ─"))
        );
        assert!(
            shown
                .iter()
                .any(|l| l.starts_with("warning: herdr unreachable"))
        );
        assert!(shown.contains(&"a has no live pane to focus".to_string()));
    }

    #[test]
    fn a_note_given_at_start_shows_until_a_key_is_pressed() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = App::new(Options::default(), truecolor()).noting(Some("why here".into()));
        let request = app.tick(now).expect("first read is due");
        app.apply(serve_quiet(request, &herdr, &ledger), now)
            .unwrap();
        let noted = |app: &App| {
            lines(&render_tall(app, now))
                .iter()
                .any(|l| l.starts_with("│ why here "))
        };
        assert!(noted(&app));

        press(&mut app, &[KeyCode::Down], &herdr, &ledger);

        assert!(!noted(&app));
    }

    #[test]
    fn overflowing_notes_drop_the_oldest_whole_rather_than_its_start() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.malformed_agents = true;
        let now = Instant::now();
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        let terminal = render_at(&app, now, 30, 14);
        assert_eq!(
            shown_notes(&terminal),
            ["a has no live pane to focus"],
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_note_too_long_for_the_notes_area_is_cut_at_its_end() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.unreachable = true;
        let now = Instant::now();
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        let terminal = render_at(&app, now, 20, 6);
        assert_eq!(
            shown_notes(&terminal),
            ["a has no live pan"],
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_short_window_scrolls_to_keep_the_selection_in_view() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        press(&mut app, &[KeyCode::Down; 9], &herdr, &ledger);
        let mut terminal = Terminal::new(TestBackend::new(72, 8)).unwrap();
        terminal.draw(|f| app.draw(f, now)).unwrap();
        let shown = text(&terminal);
        assert_eq!(
            selected(&terminal),
            "w2:p7  /src/elsewhere  poking around",
            "{shown:#?}"
        );
        assert!(shown[0].starts_with("╭ loopherd "));
        assert_eq!(
            shown[5],
            "gone: no live agent matches it; `loopherd revive` can bring it back"
        );
        assert!(shown[6].starts_with("q quit"));
    }

    #[test]
    fn enter_on_a_listed_stray_focuses_its_pane() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        press(&mut app, &[KeyCode::Down; 9], &herdr, &ledger);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        assert_eq!(herdr.focused(), ["w2:p7"]);
    }

    #[test]
    fn only_reads_and_focus_reach_herdr_and_the_ledger_is_untouched() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let before = ledger.0.clone();
        let mut app = app(&herdr, &ledger, now);
        let every_key = [
            KeyCode::Char('x'),
            KeyCode::Char('a'),
            KeyCode::Enter,
            KeyCode::Down,
            KeyCode::Enter,
            KeyCode::Char('j'),
            KeyCode::Char('k'),
            KeyCode::Up,
            KeyCode::Char('x'),
            KeyCode::Char('q'),
        ];
        for _ in 0..12 {
            press(&mut app, &every_key, &herdr, &ledger);
            press(&mut app, &[KeyCode::Down], &herdr, &ledger);
        }
        assert!(app.quit());
        assert_eq!(herdr.mutations(), 0);
        assert!(!herdr.focused().is_empty());
        assert_eq!(ledger.0, before);
    }

    #[test]
    fn a_malformed_agent_list_shows_the_ledger_as_unknown_with_the_error() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.malformed_agents = true;
        let now = Instant::now();
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Enter], &herdr, &ledger);
        assert!(herdr.focused().is_empty());
        assert!(!app.quit());
        let terminal = render(&app, now);
        let shown = text(&terminal);
        assert!(
            selected(&terminal).starts_with("? a     unknown"),
            "{shown:?}"
        );
        assert!(
            text(&render_tall(&app, now))
                .iter()
                .any(|l| l.starts_with("╭ strays unknown (herdr's agent list unreadable) ─"))
        );
        assert!(
            notes_from(&terminal, "error:").starts_with(
                "error: herdr's `agent list` output is malformed, every status is unknown: "
            ),
            "{shown:?}"
        );
        assert!(shown.contains(&"a has no live pane to focus".to_string()));
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::from(code)
    }

    /// Runs the real loop on a test terminal with herdr reads served by the
    /// reader thread, feeding `keys` one per tick. Its exit code, or `None` if
    /// it hadn't returned within five seconds.
    fn run_scripted(herdr: FakeHerdr, keys: Vec<Option<KeyEvent>>, stop: i32) -> Option<i32> {
        run_scripted_within(herdr, keys, stop, Duration::from_secs(5))
    }

    /// The loop's exit code, if it ends within `wait`.
    fn run_scripted_within(
        herdr: FakeHerdr,
        keys: Vec<Option<KeyEvent>>,
        stop: i32,
        wait: Duration,
    ) -> Option<i32> {
        let events = keys.into_iter().map(|key| key.map(Event::Key)).collect();
        run_events_within(herdr, events, stop, wait)
    }

    /// The loop's exit code, if it ends within `wait`, reading `events` one per tick.
    fn run_events_within(
        herdr: FakeHerdr,
        events: Vec<Option<Event>>,
        stop: i32,
        wait: Duration,
    ) -> Option<i32> {
        let (done, finished) = mpsc::channel();
        std::thread::spawn(move || {
            let reader = spawn_reader(herdr, MemAuthority::new(ledger()), nowhere());
            let watch = watch(FakeSubscriber::default());
            let mut terminal = Terminal::new(TestBackend::new(72, 14)).unwrap();
            let mut events = events.into_iter();
            let stop = AtomicI32::new(stop);
            let code = run_loop(
                &mut terminal,
                App::new(Options::default(), truecolor()),
                &reader,
                &watch,
                |_| Ok(events.next().flatten()),
                &stop,
                std::path::Path::new("/nonexistent/config.toml"),
            );
            let _ = done.send(code.unwrap());
        });
        finished.recv_timeout(wait).ok()
    }

    #[test]
    fn q_quits_while_a_herdr_read_hangs() {
        let (_release, gate) = mpsc::channel();
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        let keys = vec![
            None,
            Some(key(KeyCode::Char('x'))),
            Some(key(KeyCode::Char('j'))),
            Some(key(KeyCode::Enter)),
            Some(key(KeyCode::Char('q'))),
        ];
        assert_eq!(run_scripted(herdr, keys, 0), Some(0));
    }

    #[test]
    fn a_theme_picked_while_a_herdr_read_hangs_is_saved_before_quitting() {
        let (_release, gate) = mpsc::channel();
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let reader = spawn_reader(herdr, MemAuthority::new(ledger()), nowhere());
        let mut keys = vec![
            None,
            Some(key(KeyCode::Char('t'))),
            Some(key(KeyCode::Char('q'))),
        ]
        .into_iter()
        .map(|key| key.map(Event::Key));
        let code = run_loop(
            &mut Terminal::new(TestBackend::new(72, 14)).unwrap(),
            App::new(Options::default(), truecolor()),
            &reader,
            &watch(FakeSubscriber::default()),
            |_| Ok(keys.next().flatten()),
            &AtomicI32::new(0),
            &config,
        );
        assert_eq!(code.unwrap(), 0);
        assert_eq!(
            crate::config::view_theme(&config),
            (Palette::Catppuccin, None)
        );
    }

    #[test]
    fn escape_quits_while_a_herdr_read_hangs() {
        let (_release, gate) = mpsc::channel();
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        let keys = vec![None, Some(key(KeyCode::Esc))];
        assert_eq!(run_scripted(herdr, keys, 0), Some(0));
    }

    #[test]
    fn ctrl_c_quits_while_a_herdr_read_hangs() {
        let (_release, gate) = mpsc::channel();
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(run_scripted(herdr, vec![None, Some(ctrl_c)], 0), Some(0));
    }

    #[test]
    fn ctrl_c_while_the_shepherd_comes_up_waits_for_it_and_a_second_quits_at_once() {
        let ctrl_c = Some(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        let summon_then = |presses: usize| {
            let (release, gate) = mpsc::channel::<()>();
            let mut herdr = herdr();
            herdr.agents_gate = Some(gate.into());
            let mut keys = vec![None, Some(key(KeyCode::Char('s')))];
            keys.extend(std::iter::repeat_n(ctrl_c, presses));
            let code = run_scripted_within(herdr, keys, 0, Duration::from_millis(500));
            drop(release);
            code
        };

        assert_eq!(summon_then(1), None);
        assert_eq!(summon_then(2), Some(0));
    }

    fn mouse(kind: MouseEventKind) -> Event {
        Event::Mouse(MouseEvent {
            kind,
            column: 3,
            row: 4,
            modifiers: KeyModifiers::NONE,
        })
    }

    #[test]
    fn the_mouse_wheel_moves_the_selection_exactly_as_the_arrows_do() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut wheeled = app(&herdr, &ledger, now);
        let mut arrowed = app(&herdr, &ledger, now);
        let turns = [MouseEventKind::ScrollDown; 2]
            .into_iter()
            .chain([MouseEventKind::ScrollUp; 3])
            .chain([MouseEventKind::ScrollDown; 9]);
        let mut rows = HashSet::new();
        for turn in turns {
            let key = input_key(mouse(turn)).expect("a wheel turn reads as a key");
            press(&mut wheeled, &[key.code], &herdr, &ledger);
            let arrow = match turn {
                MouseEventKind::ScrollDown => KeyCode::Down,
                _ => KeyCode::Up,
            };
            press(&mut arrowed, &[arrow], &herdr, &ledger);
            let row = selected(&render(&wheeled, now));
            assert_eq!(row, selected(&render(&arrowed, now)), "{turn:?}");
            rows.insert(row);
        }
        assert!(rows.len() > 2, "the selection moved: {rows:?}");
    }

    #[test]
    fn clicks_drags_and_moves_are_not_keys() {
        for kind in [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Right),
            MouseEventKind::Moved,
            MouseEventKind::ScrollLeft,
            MouseEventKind::ScrollRight,
        ] {
            assert_eq!(input_key(mouse(kind)), None, "{kind:?}");
        }
    }

    #[test]
    fn clicks_drags_and_moves_leave_the_loop_running() {
        let events = [
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
            MouseEventKind::Up(MouseButton::Left),
            MouseEventKind::Moved,
        ]
        .into_iter()
        .map(|kind| Some(mouse(kind)))
        .collect();
        let code = run_events_within(herdr(), events, 0, Duration::from_millis(500));
        assert_eq!(code, None);
    }

    /// Runs the real loop over a view already read, with no reader answering,
    /// and returns the terminal as it was last drawn.
    fn loop_over_a_read_view(
        next_event: impl FnMut(Duration) -> Result<Option<Event>>,
        stop: &AtomicI32,
    ) -> (Terminal<TestBackend>, i32) {
        let (requests, _unserved) = mpsc::channel();
        let (_unanswered, responses) = mpsc::channel();
        let mut terminal = Terminal::new(TestBackend::new(72, 24)).unwrap();
        let code = run_loop(
            &mut terminal,
            app(&herdr(), &ledger(), Instant::now()),
            &(requests, responses),
            &watch(FakeSubscriber::default()),
            next_event,
            stop,
            std::path::Path::new("/nonexistent/config.toml"),
        );
        (terminal, code.unwrap())
    }

    fn loop_until_q(events: Vec<Event>) -> Terminal<TestBackend> {
        let q = Event::Key(key(KeyCode::Char('q')));
        let mut events = events.into_iter().chain([q]);
        let (terminal, code) = loop_over_a_read_view(|_| Ok(events.next()), &AtomicI32::new(0));
        assert_eq!(code, 0);
        terminal
    }

    #[test]
    fn wheel_turns_through_the_loop_move_the_selected_row() {
        // Each run of the loop has its own clock, so only the pane is compared:
        // the rest of the row holds a spinner frame.
        let pane_after = |turns: &[MouseEventKind]| {
            let row = selected(&loop_until_q(turns.iter().copied().map(mouse).collect()));
            let (_, pane) = row.rsplit_once('/').expect("a row ending in its pane");
            pane.to_string()
        };
        let (down, up) = (MouseEventKind::ScrollDown, MouseEventKind::ScrollUp);

        assert_eq!(pane_after(&[]), "w1:pb");
        assert_eq!(pane_after(&[down]), "w1:pa");
        assert_eq!(pane_after(&[down, down]), "w1:pc");
        assert_eq!(pane_after(&[down, down, up]), "w1:pa");
        assert_eq!(pane_after(&[down, up]), "w1:pb");
    }

    #[test]
    fn mouse_events_that_are_not_keys_do_not_redraw() {
        for kind in [
            MouseEventKind::Moved,
            MouseEventKind::Down(MouseButton::Left),
            MouseEventKind::Drag(MouseButton::Left),
        ] {
            let draws = loop_until_q(vec![mouse(kind); 500]).get_frame().count();
            assert!(draws < 10, "{draws} draws for 500 of {kind:?}");
        }
    }

    #[test]
    fn a_steady_stream_of_moves_does_not_hold_up_the_tick() {
        let stop = AtomicI32::new(0);
        let started = Instant::now();
        let moving_forever = |_| {
            stop.store(libc::SIGTERM, Ordering::Relaxed);
            assert!(started.elapsed() < Duration::from_secs(5), "never ticked");
            std::thread::sleep(Duration::from_millis(1));
            Ok(Some(mouse(MouseEventKind::Moved)))
        };
        let (_, code) = loop_over_a_read_view(moving_forever, &stop);
        assert_eq!(code, 128 + libc::SIGTERM);
    }

    #[test]
    fn a_resize_ends_the_wait_for_a_key_at_once() {
        let mut unread = vec![
            mouse(MouseEventKind::Moved),
            Event::Resize(80, 24),
            Event::Key(key(KeyCode::Char('q'))),
        ]
        .into_iter();
        let ended_by = next_key(&mut |_| Ok(unread.next()), Duration::from_secs(60)).unwrap();
        assert_eq!(ended_by, None, "the wait went on past the resize");
        assert_eq!(unread.len(), 1, "the wait ended before the resize");
    }

    #[test]
    fn a_panic_releases_the_mouse_before_the_earlier_hook_restores_the_terminal() {
        let calls = std::sync::Mutex::new(vec![]);
        releasing_first(
            || calls.lock().unwrap().push("release mouse"),
            || calls.lock().unwrap().push("earlier hook"),
        );
        assert_eq!(*calls.lock().unwrap(), ["release mouse", "earlier hook"]);
    }

    #[test]
    fn a_stop_signal_ends_the_loop_with_128_plus_its_number() {
        let (_release, gate) = mpsc::channel();
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        assert_eq!(
            run_scripted(herdr, vec![], libc::SIGTERM),
            Some(128 + libc::SIGTERM)
        );
    }

    /// A pty whose other end hangs its tty up when dropped.
    struct Pty {
        master: std::os::fd::OwnedFd,
        tty: std::fs::File,
    }

    impl Pty {
        fn open() -> Pty {
            let master = open_terminal("/dev/ptmx").into();
            let tty = open_terminal(pty_name(&master).to_str().unwrap());
            Pty { master, tty }
        }

        fn hang_up(self) -> std::fs::File {
            drop(self.master);
            self.tty
        }
    }

    /// Opened through std, which sets O_CLOEXEC, so no child another test
    /// spawns inherits the fd and holds off a hangup.
    fn open_terminal(path: &str) -> std::fs::File {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY)
            .open(path)
            .unwrap()
    }

    /// Unlocks the pty and names its tty. ptsname answers from one shared
    /// buffer, so only one test may be reading it at a time.
    fn pty_name(master: &std::os::fd::OwnedFd) -> std::ffi::CString {
        use std::os::fd::AsRawFd;
        static PTSNAME: std::sync::Mutex<()> = std::sync::Mutex::new(());
        let _held = PTSNAME.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: grantpt, unlockpt and ptsname take the open master's fd;
        // ptsname's buffer is copied while the lock keeps it from being reused.
        unsafe {
            assert_eq!(libc::grantpt(master.as_raw_fd()), 0);
            assert_eq!(libc::unlockpt(master.as_raw_fd()), 0);
            std::ffi::CStr::from_ptr(libc::ptsname(master.as_raw_fd())).to_owned()
        }
    }

    fn watched(tty: &std::fs::File) -> WatchedTty {
        WatchedTty(std::os::fd::AsRawFd::as_raw_fd(tty))
    }

    fn draw_failed() -> Result<i32> {
        Err(anyhow!("draw: EIO"))
    }

    fn restore_failed() -> std::io::Result<()> {
        Err(std::io::Error::other("restore failed"))
    }

    #[test]
    fn a_stop_signal_wins_over_an_error_from_the_loop_or_the_restore() {
        let pty = Pty::open();
        for (result, restored) in [
            (draw_failed(), Ok(())),
            (Ok(0), restore_failed()),
            (draw_failed(), restore_failed()),
        ] {
            let stop = AtomicI32::new(libc::SIGTERM);
            let code = settle(result, restored, &stop, &watched(&pty.tty));
            assert_eq!(code.unwrap(), 128 + libc::SIGTERM);
        }
    }

    #[test]
    fn an_error_waits_for_a_hangup_that_lands_after_it() {
        for (result, restored) in [(draw_failed(), Ok(())), (Ok(0), restore_failed())] {
            let Pty { master, tty } = Pty::open();
            let late_hangup = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(50));
                drop(master);
            });
            let code = settle(result, restored, &AtomicI32::new(0), &watched(&tty));
            late_hangup.join().unwrap();
            assert_eq!(code.unwrap(), 128 + libc::SIGHUP);
        }
    }

    #[test]
    fn an_error_with_no_hangup_is_the_exit() {
        let pty = Pty::open();
        for (result, restored, error) in [
            (draw_failed(), Ok(()), "draw: EIO"),
            (Ok(0), restore_failed(), "restore failed"),
        ] {
            let code = settle(result, restored, &AtomicI32::new(0), &watched(&pty.tty));
            assert_eq!(format!("{:#}", code.unwrap_err()), error);
        }
    }

    #[test]
    fn a_clean_exit_does_not_wait_for_a_hangup() {
        let tty = Pty::open().hang_up();
        let stop = AtomicI32::new(0);
        let code = settle(Ok(0), Ok(()), &stop, &watched(&tty));
        assert_eq!(code.unwrap(), 0);
        assert_eq!(stop.load(Ordering::Relaxed), 0, "waited for a hangup");
    }

    #[test]
    fn a_view_whose_draw_fails_as_its_terminal_hangs_up_keeps_its_record() {
        let tty = Pty::open().hang_up();
        for signal_landed in [libc::SIGHUP, 0] {
            let stop = AtomicI32::new(signal_landed);
            let mut forgot = false;
            let code = crate::run_recorded(
                || settle(draw_failed(), Ok(()), &stop, &watched(&tty)),
                || forgot = true,
            );
            assert!(!forgot, "forgot the record on {code:?}");
        }
    }

    #[test]
    fn a_hung_up_terminal_stores_sighup_without_waiting_out_the_grace() {
        let tty = Pty::open().hang_up();
        let stop = AtomicI32::new(0);
        let started = Instant::now();
        watched(&tty).await_hangup(&stop);
        assert!(started.elapsed() < HANGUP_GRACE);
        assert_eq!(stop.load(Ordering::Relaxed), libc::SIGHUP);
    }

    #[test]
    fn an_open_terminal_is_given_about_half_a_second_to_hang_up() {
        let pty = Pty::open();
        let stop = AtomicI32::new(0);
        let started = Instant::now();
        watched(&pty.tty).await_hangup(&stop);
        let waited = started.elapsed();
        assert!(waited >= Duration::from_millis(400), "{waited:?}");
        assert!(waited < Duration::from_secs(5), "{waited:?}");
        assert_eq!(stop.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_tty_reports_a_hangup_once_its_other_end_closes() {
        use std::os::fd::AsRawFd;
        let pty = Pty::open();
        assert!(!hung_up(pty.tty.as_raw_fd(), Duration::from_millis(20)));
        let tty = pty.hang_up();
        assert!(hung_up(tty.as_raw_fd(), Duration::from_secs(5)));
    }

    #[test]
    fn a_child_started_while_a_pty_is_open_does_not_hold_off_its_hangup() {
        use std::os::fd::AsRawFd;
        let pty = Pty::open();
        let mut child = std::process::Command::new("cat")
            .stdin(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let tty = pty.hang_up();
        let hangup_seen = hung_up(tty.as_raw_fd(), Duration::from_secs(5));
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(hangup_seen, "the child kept the pty open");
    }

    #[test]
    fn sigterm_and_sighup_set_the_stop_signal_instead_of_killing_the_process() {
        catch_stop_signals().unwrap();
        for signal in [libc::SIGHUP, libc::SIGTERM] {
            STOP_SIGNAL.store(0, Ordering::Relaxed);
            // SAFETY: the handler installed above only stores an atomic.
            assert_eq!(unsafe { libc::raise(signal) }, 0);
            assert_eq!(STOP_SIGNAL.load(Ordering::Relaxed), signal);
        }
        STOP_SIGNAL.store(0, Ordering::Relaxed);
    }

    #[test]
    fn a_read_slower_than_the_poll_keeps_the_last_view_and_says_so() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        assert_eq!(app.tick(t0 + Duration::from_secs(1)), None);
        let request = app.tick(t0 + POLL);
        assert_eq!(request, Some(Request::Read(Options::default())));
        assert_eq!(
            app.tick(t0 + POLL * 3),
            None,
            "one read in flight at a time"
        );
        let terminal = render(&app, t0 + POLL + Duration::from_secs(6));
        let shown = text(&terminal);
        assert!(selected(&terminal).starts_with("⚠ b     blocked"));
        assert!(shown.contains(&"herdr hasn't answered for 6s; showing the last read".to_string()));
    }

    #[test]
    fn a_read_for_options_since_toggled_is_ignored() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        let stale = serve_quiet(Request::Read(app.options), &herdr, &ledger);
        let toggled = app.press(KeyCode::Char('x'), now).unwrap();
        app.apply(stale, now).unwrap();
        assert!(
            !text(&render_tall(&app, now))
                .contains(&"w2:p7  /src/elsewhere  poking around".to_string())
        );
        app.apply(serve_quiet(toggled, &herdr, &ledger), now)
            .unwrap();
        assert!(
            text(&render_tall(&app, now))
                .contains(&"w2:p7  /src/elsewhere  poking around".to_string())
        );
    }

    #[test]
    fn says_it_is_reading_before_the_first_read_arrives() {
        let now = Instant::now();
        let shown = text(&render(&App::new(Options::default(), truecolor()), now));
        assert!(
            shown.contains(&"reading herdr and the ledger…".to_string()),
            "{shown:#?}"
        );
    }

    #[test]
    fn an_event_requests_a_read_before_the_poll_would() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        let soon = t0 + Duration::from_millis(100);
        assert_eq!(app.tick(soon), None);
        app.invalidate();
        assert_eq!(app.tick(soon), Some(Request::Read(Options::default())));
    }

    #[test]
    fn events_during_a_read_queue_one_more_read_not_one_each() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        let soon = t0 + Duration::from_millis(100);
        app.invalidate();
        let in_flight = app.tick(soon).unwrap();
        app.invalidate();
        app.invalidate();
        assert_eq!(app.tick(soon), None, "one read in flight at a time");
        app.apply(serve_quiet(in_flight, &herdr, &ledger), soon)
            .unwrap();
        let follow_up = app.tick(soon).expect("one read follows the events");
        app.apply(serve_quiet(follow_up, &herdr, &ledger), soon)
            .unwrap();
        assert_eq!(app.tick(soon), None);
    }

    #[test]
    fn polls_every_10s_while_subscribed_and_every_2s_otherwise() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        app.set_live(true);
        assert_eq!(app.tick(t0 + Duration::from_secs(9)), None);
        let request = app.tick(t0 + Duration::from_secs(10)).unwrap();
        let t1 = t0 + Duration::from_secs(10);
        app.apply(serve_quiet(request, &herdr, &ledger), t1)
            .unwrap();
        app.set_live(false);
        assert_eq!(app.tick(t1 + Duration::from_secs(1)), None);
        assert!(app.tick(t1 + Duration::from_secs(2)).is_some());
    }

    #[test]
    fn watches_the_panes_of_live_members_and_listed_strays() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        assert_eq!(app.panes(), ["w1:pb", "w1:pa", "w1:pc"]);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        assert_eq!(app.panes(), ["w1:pb", "w1:pa", "w1:pc", "w2:p7"]);
    }

    #[test]
    fn a_read_with_herdr_trouble_polls_every_2s_even_while_subscribed() {
        let ledger = ledger();
        let mut herdr = herdr();
        herdr.malformed_agents = true;
        let t0 = Instant::now();
        let mut app = app(&herdr, &ledger, t0);
        app.set_live(true);
        assert!(app.tick(t0 + POLL).is_some());
    }

    #[test]
    fn an_unreadable_pause_still_polls_every_10s_while_subscribed() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("paused")).unwrap();
        std::fs::write(root.path().join("paused/prs"), "not json").unwrap();
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = App::new(Options::default(), truecolor());
        app.set_live(true);
        let request = app.tick(t0).unwrap();
        let response = serve_in(
            request,
            &herdr,
            MemAuthority::new(ledger.clone())
                .paused_in(&root.path().join("paused"))
                .herds_in(root.path()),
            &Dirs {
                local_mailboxes: quiet_mail(&ledger).path().into(),
                herds: plain_herds(),
                config: root.path().join("config.toml"),
                ..nowhere()
            },
        );
        app.apply(response, t0).unwrap();
        assert!(
            text(&render(&app, t0))
                .iter()
                .any(|l| l.starts_with("warning: prs's pause is unreadable")),
            "the pause warning shows"
        );
        assert_eq!(app.tick(t0 + POLL), None);
        assert!(app.tick(t0 + SUBSCRIBED_POLL).is_some());
    }

    #[test]
    fn a_herdr_event_reaches_the_loop_as_a_read_well_before_the_poll() {
        // A rendezvous gate: a send goes through only while a read waits on it.
        let (release, gate) = mpsc::sync_channel(0);
        let mut herdr = herdr();
        herdr.agents_gate = Some(gate.into());
        let fake = FakeSubscriber::default();
        let subscriber = fake.clone();
        // Without sessions, so the first events hold no transcript read back
        // for a poll of its own.
        let mut ledger = ledger();
        for member in ledger.0.values_mut() {
            member.session_id = None;
        }
        let (quit, quitting) = mpsc::channel::<()>();
        let looping = std::thread::spawn(move || {
            let reader = spawn_reader(herdr, MemAuthority::new(ledger), nowhere());
            let watch = watch(subscriber);
            let mut terminal = Terminal::new(TestBackend::new(72, 14)).unwrap();
            run_loop(
                &mut terminal,
                App::new(Options::default(), truecolor()),
                &reader,
                &watch,
                |timeout| {
                    std::thread::sleep(timeout.min(Duration::from_millis(5)));
                    Ok(quitting
                        .try_recv()
                        .ok()
                        .map(|()| Event::Key(key(KeyCode::Char('q')))))
                },
                &AtomicI32::new(0),
                std::path::Path::new("/nonexistent/config.toml"),
            )
        });
        let read_within = |wait: Duration| {
            let deadline = Instant::now() + wait;
            loop {
                match release.try_send(()) {
                    Ok(()) => return true,
                    Err(mpsc::TrySendError::Full(())) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(5))
                    }
                    Err(_) => return false,
                }
            }
        };
        let settled_by = Instant::now() + Duration::from_secs(3);
        while read_within(Duration::from_millis(300)) {
            assert!(Instant::now() < settled_by, "reads kept coming unprompted");
        }
        assert!(
            !read_within(POLL + Duration::from_millis(500)),
            "subscribed, the poll slows past 2s"
        );
        fake.push(Which::Lifecycle);
        assert!(
            read_within(Duration::from_secs(1)),
            "the event brought no read"
        );
        quit.send(()).unwrap();
        assert_eq!(looping.join().unwrap().unwrap(), 0);
    }

    /// The pane's box: its rows from its top border down, cut to its columns.
    fn pane(terminal: &Terminal<TestBackend>, title: &str) -> Vec<String> {
        let lines = lines(terminal);
        let top = format!("╭ {title} ");
        let (y, x) = lines
            .iter()
            .enumerate()
            .find_map(|(y, l)| l.find(&top).map(|x| (y, l[..x].chars().count())))
            .unwrap_or_else(|| panic!("no pane {title:?} in {lines:#?}"));
        lines[y..]
            .iter()
            .map(|l| l.chars().skip(x).collect::<String>())
            .take_while(|l| !l.starts_with('╰'))
            .collect()
    }

    /// The pane's text rows, borders trimmed.
    fn pane_text(terminal: &Terminal<TestBackend>, title: &str) -> Vec<String> {
        pane(terminal, title)[1..]
            .iter()
            .map(|l| l.trim_matches(['│', ' ']).to_string())
            .collect()
    }

    #[test]
    fn the_detail_sits_beside_the_list_while_the_list_shows_the_columns_through_the_branchs_start()
    {
        let (herdr, now) = (herdr(), Instant::now());
        let app = app(&herdr, &ledger(), now);

        // The stray panel's 54 columns outgrow the tables; 39 go through the 6-column branch.
        let wide = render_at(&app, now, 120, 20);
        let (x, y) = pos(&wide, "╭ b ");
        assert_eq!(x, 55, "{:#?}", lines(&wide));
        assert_eq!(cell(&wide, (x, y)).fg, PURPLE);
        assert!(lines(&wide)[y as usize].starts_with("│╭ prs "));

        let beside = render_at(&app, now, 81, 20);
        assert_eq!(pos(&beside, "╭ b ").0, 40, "{:#?}", lines(&beside));

        let narrow = render_at(&app, now, 80, 20);
        assert!(
            lines(&narrow)[2].starts_with("│╭ prs ") && lines(&narrow)[2].ends_with("─╮│"),
            "the list fills the width: {:#?}",
            lines(&narrow)
        );
    }

    /// A pause whose reason makes the title wider than any row.
    const LONG_PAUSE: &str = r#"{"since": "2026-11-05T09:00:00Z", "reason": "hold every merge until the release branch is cut, tagged, published and announced, then resume the herd"}"#;

    #[test]
    fn a_long_pause_reason_widens_the_list_but_never_stacks_the_detail() {
        let now = Instant::now();
        let app = paused_app(LONG_PAUSE, now);

        // The unpaused threshold holds: 39 columns go through the 6-column branch.
        let beside = render_at(&app, now, 81, 20);
        assert_eq!(pos(&beside, "╭ b ").0, 40, "{:#?}", lines(&beside));
        let narrow = render_at(&app, now, 80, 20);
        assert_eq!(pos(&narrow, "╭ b ").0, 1, "stacked: {:#?}", lines(&narrow));

        // All the room goes to the list, leaving the detail its 40 columns.
        let wide = render_at(&app, now, 140, 20);
        assert_eq!(pos(&wide, "╭ b ").0, 99, "{:#?}", lines(&wide));
        assert!(
            title_row(&wide, "prs").starts_with("│╭ prs  ⏸ hold every merge until the release"),
            "the reason shows until the list's edge cuts it: {:#?}",
            lines(&wide)
        );
    }

    #[test]
    fn a_long_pause_reason_never_stacks_the_detail_of_a_list_cut_to_a_long_branchs_start() {
        let now = Instant::now();
        let (ledger, _worktree) = long_branch_ledger();
        let app = paused_app_on(&ledger, LONG_PAUSE, now);

        // The unpaused threshold holds: 41 columns go through `feat/LH-`.
        let beside = render_at(&app, now, 83, 20);
        assert_eq!(pos(&beside, "╭ b ").0, 42, "{:#?}", lines(&beside));
        let narrow = render_at(&app, now, 82, 20);
        assert_eq!(pos(&narrow, "╭ b ").0, 1, "stacked: {:#?}", lines(&narrow));
    }

    /// The fixture's ledger with `a`'s worktree on a 25-column branch, so its
    /// list needs 71 columns whole and 41 to show the columns through
    /// `feat/LH-`.
    fn long_branch_ledger() -> (MemLedger, tempfile::TempDir) {
        let mut ledger = ledger();
        let worktree = on("feat/LH-533-a-long-branch");
        let a = ledger.0.get_mut("a").unwrap();
        a.repo = worktree.path().into();
        a.worktree = Some(worktree.path().into());
        (ledger, worktree)
    }

    /// The app over [`long_branch_ledger`], with `b`'s detail selected.
    fn on_a_long_branch(now: Instant) -> (App, tempfile::TempDir) {
        let (ledger, worktree) = long_branch_ledger();
        (app(&herdr(), &ledger, now), worktree)
    }

    #[test]
    fn wide_enough_for_the_whole_tables_the_list_takes_their_width_and_the_detail_the_rest() {
        let now = Instant::now();
        let (app, _worktree) = on_a_long_branch(now);

        let terminal = render_at(&app, now, 140, 20);

        let title = &lines(&terminal)[2];
        assert!(title.starts_with("│╭ prs "), "{:#?}", lines(&terminal));
        assert_eq!(pos(&terminal, "╭ b ").0, 72, "{:#?}", lines(&terminal));
        assert!(title.ends_with("─╮│"), "{:#?}", lines(&terminal));
        assert!(
            lines(&terminal)[5].contains("feat/LH-533-a-long-branch  w1:ta/w1:pa││"),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn the_detail_stays_beside_a_list_cut_to_the_branchs_first_eight_characters() {
        let now = Instant::now();
        let (app, _worktree) = on_a_long_branch(now);

        let terminal = render_at(&app, now, 83, 20);

        // 81 body columns: 41 for the list, 40 for the detail.
        assert_eq!(pos(&terminal, "╭ b ").0, 42, "{:#?}", lines(&terminal));
        assert!(
            lines(&terminal)[5].ends_with(
                "working               feat/LH-││ worktree /nonexistent/wt-b           ││"
            ),
            "the branch keeps its head: {:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_reviewer_running_mark_that_would_stack_the_detail_drops_and_keeps_the_pr_and_branch() {
        let now = Instant::now();
        let mut ledger = ledger();
        let worktree = on("feat/LH-533-a-long-branch");
        let a = ledger.0.get_mut("a").unwrap();
        a.repo = worktree.path().into();
        a.worktree = Some(worktree.path().into());
        let mut lead = entry("lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let herdr = herdr().with_raw_agent(agent(Some("lead"), "w1:plead", AgentStatus::Idle));
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", done("https://github.com/o/r/pull/630"));
        post(
            mail.path(),
            "lead",
            Body::SubagentStart(report::Subagent {
                id: "r1".into(),
                agent_type: "reviewer".into(),
                description: Some("Review PR 630".into()),
                session: Some("sess-lead".into()),
                meta: None,
            }),
        );
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);

        // 92 columns keep the unmarked list's columns through `feat/LH-` beside the detail.
        let narrow = lines(&render_at(&app, now, 92, 20));
        assert!(narrow[2].contains("╮╭"), "{narrow:#?}");
        assert!(
            narrow
                .iter()
                .any(|r| r.contains("⠋ a            working           #630  feat/LH-││")),
            "{narrow:#?}"
        );
        assert!(
            narrow.iter().any(|r| r.contains("Review PR 630 → a")),
            "{narrow:#?}"
        );
        assert!(
            !narrow.iter().any(|r| r.contains("reviewer running")),
            "{narrow:#?}"
        );

        let wide = lines(&render_at(&app, now, 160, 20));
        assert!(wide[2].contains("╮╭"), "{wide:#?}");
        let a = wide.iter().find(|r| r.contains("⠋ a ")).unwrap();
        assert!(a.contains(" working · reviewer running "), "{wide:#?}");
        assert!(a.contains(" #630  feat/LH-533-a-long-branch "), "{wide:#?}");
    }

    #[test]
    fn a_column_short_of_the_branchs_first_eight_characters_the_detail_stacks() {
        let now = Instant::now();
        let (app, _worktree) = on_a_long_branch(now);

        let terminal = render_at(&app, now, 82, 20);

        assert_eq!(pos(&terminal, "╭ b ").0, 1, "{:#?}", lines(&terminal));
    }

    #[test]
    fn beside_the_list_the_detail_fills_the_body_with_no_gap() {
        let now = Instant::now();
        let (app, _worktree) = on_a_long_branch(now);

        for width in [83, 100, 121, 160] {
            let terminal = render_at(&app, now, width, 20);
            let title = &lines(&terminal)[2];
            assert!(
                title.starts_with("│╭ prs ") && title.contains("╮╭ b ") && title.ends_with("─╮│"),
                "at {width}: {:#?}",
                lines(&terminal)
            );
        }
    }

    #[test]
    fn a_stray_row_wider_than_the_herd_tables_widens_the_list_or_stacks_the_detail() {
        let (ledger, now) = (ledger(), Instant::now());
        let with_stray_in = |cwd: &str| {
            let mut stray = agent(None, "w2:p9", AgentStatus::Idle);
            stray.cwd = Some(cwd.into());
            herdr().with_raw_agent(stray)
        };

        // 47 columns of cwd make a 70-column stray row and a 72-column panel,
        // within the 78 a 120-column pane leaves beside a 40-column detail.
        let cwd = format!("/src/{}", "w".repeat(42));
        let herdr = with_stray_in(&cwd);
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        let beside = render_at(&app, now, 120, 30);
        let shown = lines(&beside);
        assert!(
            shown
                .iter()
                .any(|l| l.contains(&format!("w2:p9  {cwd}  poking around"))),
            "the stray row is whole: {shown:#?}"
        );
        assert_eq!(pos(&beside, "╭ b ").0, 73, "{shown:#?}");

        // 60 columns of cwd need an 85-column list, past those 78.
        let cwd = format!("/src/{}", "w".repeat(55));
        let herdr = with_stray_in(&cwd);
        let mut app = self::app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        let stacked = render_at(&app, now, 120, 30);
        let shown = lines(&stacked);
        assert!(
            shown
                .iter()
                .any(|l| l.contains(&format!("w2:p9  {cwd}  poking around"))),
            "the stray row is whole: {shown:#?}"
        );
        assert_eq!(pos(&stacked, "╭ b ").0, 1, "{shown:#?}");
    }

    #[test]
    fn a_long_subagent_row_does_not_push_the_detail_under_the_table() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let subagent = report::Subagent {
            id: "a1".into(),
            agent_type: "general-purpose".into(),
            description: Some("Investigate the flaky live test in the herdr socket".into()),
            session: Some("sess-a".into()),
            meta: None,
        };
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:00:00Z",
            Body::SubagentStart(subagent),
        );
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);

        let terminal = render_at(&app, now, 120, 20);
        assert_eq!(pos(&terminal, "╭ b ").0, 55, "{:#?}", lines(&terminal));
    }

    #[test]
    fn too_narrow_for_the_tables_beside_it_the_detail_sits_under_the_selected_herd_at_full_width() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let app = app(&herdr, &ledger, now);

        let narrow = render_at(&app, now, 72, 30);
        let shown = lines(&narrow);
        let detail = shown
            .iter()
            .position(|l| l.starts_with("│╭ b "))
            .unwrap_or_else(|| panic!("no stacked detail in {shown:#?}"));
        assert!(shown[detail].ends_with("─╮│"), "{shown:#?}");
        assert!(shown[detail - 1].starts_with("│╰─"), "{shown:#?}");
        assert!(shown[detail - 2].contains(" a "), "{shown:#?}");
        let ungrouped = pos(&narrow, "╭ ungrouped ").1 as usize;
        assert!(ungrouped > detail, "{shown:#?}");
        assert!(shown[ungrouped - 1].starts_with("│╰─"), "{shown:#?}");
    }

    #[test]
    fn selecting_a_member_of_another_herd_moves_the_stacked_detail_under_its_table() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        app.press(KeyCode::Down, now);
        app.press(KeyCode::Down, now);

        let terminal = render_at(&app, now, 72, 30);
        let shown = lines(&terminal);
        let ungrouped = pos(&terminal, "╭ ungrouped ").1 as usize;
        assert!(shown[ungrouped - 1].starts_with("│╰─"), "{shown:#?}");
        assert!(!shown.iter().any(|l| l.contains("╭ b ")), "{shown:#?}");
        let detail = pos(&terminal, "╭ c ").1 as usize;
        assert!(shown[detail - 2].contains(" old "), "{shown:#?}");
        assert!(shown[detail + 1].contains("idle"), "{shown:#?}");
    }

    #[test]
    fn the_list_scrolls_the_stacked_detail_into_view_but_never_past_the_selected_row() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        app.press(KeyCode::Down, now);
        app.press(KeyCode::Down, now);

        let roomy = lines(&render_at(&app, now, 72, 24));
        let detail = roomy
            .iter()
            .position(|l| l.starts_with("│╭ c "))
            .unwrap_or_else(|| panic!("{roomy:#?}"));
        assert!(
            roomy[detail + 5].starts_with("│╰─"),
            "the detail shows whole: {roomy:#?}"
        );
        assert!(roomy.iter().any(|l| l.contains(" ○ c ")), "{roomy:#?}");

        let cramped = text(&render_at(&app, now, 72, 10));
        let body: Vec<&str> = cramped[2..6].iter().map(String::as_str).collect();
        assert!(body[0].starts_with("○ c "), "{cramped:#?}");
        assert_eq!(body[1], "✕ old   gone                  -       w1:pold");
        assert!(body[2].starts_with("╰─"), "{cramped:#?}");
        assert!(body[3].starts_with("╭ c "), "{cramped:#?}");
    }

    #[test]
    fn with_only_strays_listed_the_detail_stacks_under_them_at_full_width() {
        let herdr = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            None,
            "w1:pa",
            AgentStatus::Idle,
        ));
        let (ledger, now) = (MemLedger::default(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);

        let terminal = render_at(&app, now, 40, 16);
        let shown = text(&terminal);
        assert!(
            shown
                .iter()
                .any(|l| l.contains("w1:pa") && l.contains("/src/elsewhere")),
            "the stray row is whole: {shown:#?}"
        );
        assert_eq!(pos(&terminal, "╭ stray ").0, 1, "{shown:#?}");
        assert!(
            shown.contains(&"cwd /src/elsewhere".to_string()),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_stacked_detail_too_far_below_to_show_scrolls_no_further_than_without_one() {
        let mut ledger = MemLedger::default();
        for i in 0..30 {
            let e = entry(&format!("m{i:02}"), Some("big"));
            ledger.0.insert(e.name.clone(), e);
        }
        let (herdr, now) = (FakeHerdr::new(&[("w1", "main")]), Instant::now());
        let root = config_dir(&[("big", "repo = \"/r\"\n")], None);
        let app = app_in(root.path(), &herdr, &ledger, now);

        let shown = text(&render_at(&app, now, 72, 24));
        assert!(shown[2].starts_with("╭ big "), "{shown:#?}");
        assert!(shown[3].starts_with("NAME "), "{shown:#?}");
        assert!(shown[4].contains(" m00 "), "{shown:#?}");
    }

    #[test]
    fn the_list_scrolls_for_a_stacked_detail_only_once_a_line_past_its_border_would_show() {
        let mut ledger = MemLedger::default();
        for i in 0..10 {
            let e = entry(&format!("m{i:02}"), Some("big"));
            ledger.0.insert(e.name.clone(), e);
        }
        let (herdr, now) = (FakeHerdr::new(&[("w1", "main")]), Instant::now());
        let root = config_dir(&[("big", "repo = \"/r\"\n")], None);
        let app = app_in(root.path(), &herdr, &ledger, now);

        let border_only = text(&render_at(&app, now, 72, 31));
        assert!(border_only[2].starts_with("╭ big "), "{border_only:#?}");

        let one_line = text(&render_at(&app, now, 72, 32));
        assert!(one_line[2].contains(" m00 "), "{one_line:#?}");
        let detail = one_line
            .iter()
            .position(|l| l.starts_with("╭ m00 "))
            .unwrap_or_else(|| panic!("{one_line:#?}"));
        assert!(!one_line[detail + 1].is_empty(), "{one_line:#?}");
    }

    fn post_at(dir: &std::path::Path, name: &str, at: &str, body: Body) {
        let at = humantime::parse_rfc3339(at).unwrap();
        FileMailboxes::at(dir)
            .append(name, &Entry::new(at, body))
            .unwrap();
    }

    /// A worktree on branch `feat/x`.
    fn on_branch() -> tempfile::TempDir {
        on("feat/x")
    }

    fn on(branch: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let ok = std::process::Command::new("git")
            .args(["init", "--quiet", "-b", branch])
            .arg(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .status()
            .unwrap()
            .success();
        assert!(ok);
        dir
    }

    fn paused(shells: u32, subagents: u32) -> Body {
        Body::Stop(report::Stop {
            background: report::Tally::Known(report::Background {
                shells,
                subagents,
                other: 0,
            }),
            crons: report::Tally::Known(0),
            error: None,
            context: None,
            window: None,
            limit: None,
            session: None,
        })
    }

    #[test]
    fn the_pane_shows_status_and_time_template_role_branch_worktree_stop_and_latest_report() {
        let mut ledger = ledger();
        let worktree = on_branch();
        let b = ledger.0.get_mut("b").unwrap();
        b.template = Some("feat".into());
        b.repo = worktree.path().into();
        b.worktree = Some(worktree.path().into());
        let (herdr, t0) = (herdr(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "b", "2026-11-16T10:00:00Z", done("older"));
        post_at(mail.path(), "b", "2026-11-16T10:05:00Z", paused(1, 2));
        post_at(
            mail.path(),
            "b",
            "2026-11-16T10:06:00Z",
            question("which base, main or next?"),
        );
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), t0);
        herdr.set_status("b", AgentStatus::Done);
        refresh_with_mail(
            &mut app,
            &herdr,
            &ledger,
            mail.path(),
            t0 + Duration::from_secs(2),
        );

        let later = t0 + Duration::from_secs(182);
        let terminal = render_fitting(&app, later, 120, 24, worktree.path());

        let shown = pane_text(&terminal, "b");
        let worktree = format!("worktree {}", worktree.path().display());
        assert_eq!(
            shown[..9],
            [
                "done for 3m",
                "feat · worker",
                "branch feat/x",
                worktree.as_str(),
                "pane w1:tb/w1:pb",
                "stop 2026-11-16 10:05 paused 1 shell, 2 subagents",
                "",
                "question 2026-11-16 10:06",
                "which base, main or next?",
            ],
            "{shown:#?}"
        );
        assert_eq!(at(&terminal, "question 2026").fg, ORANGE);
    }

    #[test]
    fn the_report_is_colored_by_its_kind() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let kinds = [
            (done("ok"), "done", Color::Green),
            (question("?"), "question", ORANGE),
            (Body::Handoff { text: "h".into() }, "handoff", PURPLE),
            (Body::Note { text: "n".into() }, "note", GREY_VIOLET),
        ];
        for (body, kind, color) in kinds {
            let mail = quiet_mail(&ledger);
            post_at(mail.path(), "b", "2026-11-16T10:00:00Z", body);
            let app = app_with_mail(&herdr, &ledger, mail.path(), now);
            let terminal = render_at(&app, now, 120, 24);
            let (x, y) = pos(&terminal, &format!("{kind} 20"));
            assert!(x > pos(&terminal, "╭ b ").0, "{kind} is in the pane");
            assert_eq!(cell(&terminal, (x, y)).fg, color, "{kind}");
        }
    }

    fn measured(context: u64, limit: u64) -> Body {
        let Body::Stop(stop) = paused(0, 0) else {
            unreachable!()
        };
        Body::Stop(report::Stop {
            context: Some(context),
            limit: Some(limit),
            ..stop
        })
    }

    #[test]
    fn each_row_gauges_its_latest_stops_context_use_violet_then_orange_from_60_then_red_from_85() {
        let (ledger, herdr, t0) = (ledger(), herdr(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", measured(88_500, 150_000));
        post(mail.path(), "c", measured(90_000, 150_000));
        post(mail.path(), "old", measured(127_500, 150_000));
        post(mail.path(), "b", measured(127_500, 150_000));
        post(mail.path(), "b", paused(0, 0));
        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);

        let terminal = render_at(&app, t0, 120, 30);

        let violet = at(&terminal, "▰▰▰▰▱▱ 59%");
        assert_eq!(violet.fg, GREY_VIOLET);
        let orange = at(&terminal, "▰▰▰▰▱▱ 60%");
        assert_eq!(orange.fg, LIGHT_ORANGE);
        let red = at(&terminal, "▰▰▰▰▰▱ 85%");
        assert_eq!(red.fg, Color::Red);
        assert!(red.modifier.contains(Modifier::BOLD));
        assert!(!violet.modifier.contains(Modifier::BOLD));
        let gauges = lines(&terminal)
            .iter()
            .filter(|l| l.contains('▰') || l.contains('▱'))
            .count();
        assert_eq!(gauges, 3, "{:#?}", lines(&terminal));
    }

    /// The ledger's members keeping their transcripts under `claude`.
    fn ledger_with_transcripts_in(claude: &std::path::Path) -> MemLedger {
        let mut ledger = ledger();
        for entry in ledger.0.values_mut() {
            entry.claude_config_dir = Some(claude.into());
        }
        ledger
    }

    /// Appends a turn at `at` with `tokens` in its context to `session`'s transcript.
    fn turn_in(claude: &std::path::Path, session: &str, at: &str, tokens: u64) {
        let project = claude.join("projects/p");
        std::fs::create_dir_all(&project).unwrap();
        let mut file = std::fs::File::options()
            .create(true)
            .append(true)
            .open(project.join(format!("{session}.jsonl")))
            .unwrap();
        file.write_all(turn_records(session, at, tokens).as_bytes())
            .unwrap();
    }

    const LONG_AGO: &str = "2020-01-01T00:00:00.000Z";
    const LATER: &str = "2100-01-01T00:00:00.000Z";

    #[test]
    fn a_member_that_never_stopped_gauges_its_transcripts_last_turn() {
        let claude = tempfile::tempdir().unwrap();
        let (ledger, herdr, t0) = (
            ledger_with_transcripts_in(claude.path()),
            herdr(),
            Instant::now(),
        );
        turn_in(claude.path(), "sess-a", LATER, 125_000);
        let mail = quiet_mail(&ledger);

        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);

        let terminal = render_at(&app, t0, 120, 30);
        // Of the built-in limit of 250k, under Opus 5.6's window.
        at(&terminal, "▰▰▰▱▱▱ 50%");
        let gauges = lines(&terminal).iter().filter(|l| l.contains('▰')).count();
        assert_eq!(gauges, 1, "{:#?}", lines(&terminal));
    }

    #[test]
    fn a_turn_after_the_last_stop_takes_over_its_gauge_and_an_earlier_one_does_not() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        let (herdr, t0) = (herdr(), Instant::now());
        let mail = quiet_mail(&ledger);
        for name in ["a", "c"] {
            post(mail.path(), name, measured(50_000, 250_000));
        }
        turn_in(claude.path(), "sess-a", LATER, 225_000);
        turn_in(claude.path(), "sess-c", LONG_AGO, 225_000);

        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);

        let terminal = render_at(&app, t0, 120, 30);
        let gauge = |name: &str| {
            let (_, y) = pos(&terminal, &format!(" {name} "));
            lines(&terminal)[usize::from(y)].clone()
        };
        assert!(gauge("a").contains("90%"), "{:#?}", lines(&terminal));
        assert!(gauge("c").contains("20%"), "{:#?}", lines(&terminal));
        assert_eq!(at(&terminal, "▰▰▰▰▰▱ 90%").fg, Color::Red);
    }

    #[test]
    fn a_fresh_start_hides_the_earlier_sessions_turn_until_the_new_one_has_its_own() {
        let claude = tempfile::tempdir().unwrap();
        let mut ledger = ledger_with_transcripts_in(claude.path());
        let (herdr, t0) = (herdr(), Instant::now());
        turn_in(claude.path(), "sess-a", LONG_AGO, 125_000);
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", measured(125_000, 250_000));
        post(mail.path(), "a", Body::Start { resumed: false });
        let gauges = |ledger: &MemLedger| {
            let app = app_with_mail(&herdr, ledger, mail.path(), t0);
            let shown = lines(&render_at(&app, t0, 120, 30));
            shown.into_iter().filter(|l| l.contains('▰')).collect()
        };
        let none: Vec<String> = gauges(&ledger);
        assert!(none.is_empty(), "{none:#?}");

        ledger.0.get_mut("a").unwrap().session_id = Some("sess-new".into());
        let none: Vec<String> = gauges(&ledger);
        assert!(none.is_empty(), "{none:#?}");

        turn_in(claude.path(), "sess-new", LATER, 50_000);
        let [filled] = <[String; 1]>::try_from(gauges(&ledger)).unwrap();
        assert!(filled.contains("20%"), "{filled}");
    }

    #[test]
    fn a_resumed_session_gauges_the_turn_it_carries_over() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        let (herdr, t0) = (herdr(), Instant::now());
        turn_in(claude.path(), "sess-a", LONG_AGO, 125_000);
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", Body::Start { resumed: true });
        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);
        at(&render_at(&app, t0, 120, 30), "▰▰▰▱▱▱ 50%");
    }

    #[test]
    fn a_missing_or_unparseable_transcript_leaves_the_stops_gauge_and_says_nothing() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        let (herdr, t0) = (herdr(), Instant::now());
        let project = claude.path().join("projects/p");
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(project.join("sess-a.jsonl"), b"\xff{\n{\"type\":\n").unwrap();
        let mail = quiet_mail(&ledger);
        for name in ["a", "c"] {
            post(mail.path(), name, measured(50_000, 250_000));
        }

        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);

        let terminal = render_at(&app, t0, 120, 30);
        let gauges = lines(&terminal)
            .iter()
            .filter(|l| l.contains("20%"))
            .count();
        assert_eq!(gauges, 2, "{:#?}", lines(&terminal));
        // `old` has no live agent, which is nothing to do with transcripts.
        let notes = app.notes(t0);
        assert!(notes.iter().all(|n| n.starts_with("gone:")), "{notes:#?}");
    }

    #[test]
    fn a_live_gauge_is_of_the_limit_the_members_stop_hook_would_use() {
        let claude = tempfile::tempdir().unwrap();
        let mut ledger = ledger_with_transcripts_in(claude.path());
        ledger.0.get_mut("a").unwrap().template = Some("t".into());
        let (herdr, t0) = (herdr(), Instant::now());
        let herd =
            "repo = \"/r\"\n[template.t]\nparams = []\nprompt = \"p\"\ncontext_limit = 100000\n";
        let root = config_dir(&[("prs", herd)], None);
        for session in ["sess-a", "sess-b"] {
            turn_in(claude.path(), session, LATER, 50_000);
        }
        let app = app_in(root.path(), &herdr, &ledger, t0);
        let terminal = render_at(&app, t0, 120, 30);
        at(&terminal, "50%");
        at(&terminal, "20%");
    }

    #[test]
    fn a_member_on_another_machine_keeps_its_stops_gauge() {
        let claude = tempfile::tempdir().unwrap();
        let mut ledger = ledger_with_transcripts_in(claude.path());
        ledger.0.get_mut("a").unwrap().host = Some("desktop".into());
        let (herdr, t0) = (herdr(), Instant::now());
        turn_in(claude.path(), "sess-a", LATER, 225_000);
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", measured(50_000, 250_000));
        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);
        at(&render_at(&app, t0, 120, 30), "20%");
    }

    #[test]
    fn ticks_and_draws_between_polls_read_no_transcript() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        let t0 = Instant::now();
        turn_in(claude.path(), "sess-a", LATER, 125_000);
        let mut view = Loop::new(&ledger, none_backgrounded);
        let (_, shown) = view.step(t0);
        let first = view.transcripts.reads;
        assert!(shown.contains("50%"), "{shown}");

        turn_in(claude.path(), "sess-a", LATER, 225_000);
        for tick in 1..20 {
            let (served, shown) = view.step(t0 + TICK * tick);
            assert_eq!((served, view.transcripts.reads), (false, first), "{tick}");
            assert!(shown.contains("50%"), "{shown}");
        }

        let (served, shown) = view.step(t0 + POLL);
        assert!(served && view.transcripts.reads.bytes > first.bytes);
        assert!(shown.contains("90%"), "{shown}");
    }

    #[test]
    fn events_between_polls_read_no_transcript_until_the_next_poll_even_while_subscribed() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        let t0 = Instant::now();
        turn_in(claude.path(), "sess-a", LATER, 125_000);
        let mut view = Loop::new(&ledger, none_backgrounded);
        view.app.set_live(true);
        view.step(t0);
        let first = view.transcripts.reads;

        for tick in 1..20 {
            turn_in(claude.path(), "sess-a", LATER, 225_000);
            view.app.invalidate();
            let (served, shown) = view.step(t0 + TICK * tick);
            assert_eq!((served, view.transcripts.reads), (true, first), "{tick}");
            assert!(shown.contains("50%"), "{shown}");
        }

        // With no event of its own, the poll reads what those held back.
        let (served, shown) = view.step(t0 + POLL);
        assert!(served && view.transcripts.reads.bytes > first.bytes);
        assert!(shown.contains("90%"), "{shown}");

        assert!(!view.step(t0 + POLL * 2).0, "nothing is held back now");
        assert!(view.step(t0 + POLL + SUBSCRIBED_POLL).0);
    }

    #[test]
    fn a_background_listing_that_never_answers_holds_up_no_refresh() {
        let claude = tempfile::tempdir().unwrap();
        let ledger = ledger_with_transcripts_in(claude.path());
        for (session, next) in [("sess-a", "next-a"), ("sess-c", "next-c")] {
            let record =
                format!("{{\"type\":\"continued-in\",\"continuedInSessionId\":\"{next}\"}}\n");
            turn_in(claude.path(), session, LATER, 225_000);
            let path = claude.path().join(format!("projects/p/{session}.jsonl"));
            let mut file = std::fs::File::options().append(true).open(path).unwrap();
            file.write_all(record.as_bytes()).unwrap();
            turn_in(claude.path(), next, LATER, 125_000);
        }
        let mut view = Loop::new(&ledger, |_, _| {
            std::thread::sleep(Duration::from_secs(60));
            BTreeSet::new()
        });
        post(view.mail.path(), "a", measured(50_000, 250_000));
        let (started, t0) = (Instant::now(), Instant::now());

        for poll in 0..3 {
            let (served, shown) = view.step(t0 + POLL * poll);
            assert!(served);
            assert!(shown.contains("20%"), "the stop's reading: {shown}");
            assert_eq!(shown.matches('%').count(), 1, "{shown}");
        }

        assert!(started.elapsed() < Duration::from_secs(30));
    }

    #[test]
    fn a_restarted_member_drops_its_last_sessions_gauge_and_a_gone_ones_is_dimmed() {
        let (ledger, herdr, t0) = (ledger(), herdr(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", measured(151_000, 150_000));
        post(mail.path(), "a", Body::Start { resumed: false });
        post(mail.path(), "old", measured(75_000, 150_000));
        let app = app_with_mail(&herdr, &ledger, mail.path(), t0);

        let terminal = render_at(&app, t0, 120, 30);

        assert!(at(&terminal, "▰▰▰▱▱▱ 50%").modifier.contains(Modifier::DIM));
        let gauges = lines(&terminal).iter().filter(|l| l.contains('▰')).count();
        assert_eq!(gauges, 1, "{:#?}", lines(&terminal));
    }

    #[test]
    fn a_worker_running_without_its_sandbox_shows_why_under_its_role() {
        let (herdr, mut ledger, now) = (herdr(), ledger(), Instant::now());
        let b = ledger.0.get_mut("b").unwrap();
        b.unsandboxed = Some("bubblewrap not installed".into());
        let mail = quiet_mail(&ledger);
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");
        assert_eq!(
            shown[1], "worker, unsandboxed: bubblewrap not installed",
            "{shown:#?}"
        );
    }

    #[test]
    fn a_member_with_an_empty_mailbox_shows_no_stop_report_or_blank_lines() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");
        assert_eq!(
            shown[..4],
            [
                "blocked",
                "worker",
                "worktree /nonexistent/wt-b",
                "pane w1:tb/w1:pb"
            ],
            "{shown:#?}"
        );
        assert!(shown[4..].iter().all(String::is_empty), "{shown:#?}");
    }

    #[test]
    fn an_attended_member_is_marked_attended_in_its_row_and_detail() {
        let (herdr, mut ledger, now) = (herdr(), ledger(), Instant::now());
        ledger.0.get_mut("b").unwrap().attended = Some(Default::default());
        let mail = quiet_mail(&ledger);
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);

        let terminal = render_at(&app, now, 120, 24);

        assert!(
            lines(&terminal).iter().any(|l| l.contains("b (attended)")),
            "{:#?}",
            lines(&terminal)
        );
        assert_eq!(pane_text(&terminal, "b")[1], "attended");
    }

    #[test]
    fn a_stop_says_finished_failed_or_what_is_unknown_without_claiming_a_pause() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let failed = Body::Stop(report::Stop {
            error: Some("rate_limit".into()),
            ..match stop() {
                Body::Stop(s) => s,
                _ => unreachable!(),
            }
        });
        let unknown = Body::Stop(report::Stop {
            background: report::Tally::Unknown(report::Unknown::Unknown),
            ..match stop() {
                Body::Stop(s) => s,
                _ => unreachable!(),
            }
        });
        for (body, line) in [
            (stop(), "finished"),
            (failed, "failed rate_limit"),
            (unknown, "background unknown"),
        ] {
            let mail = quiet_mail(&ledger);
            post_at(mail.path(), "b", "2026-11-16T10:05:00Z", body);
            let app = app_with_mail(&herdr, &ledger, mail.path(), now);
            let shown = pane_text(&render_at(&app, now, 120, 24), "b");
            assert!(
                shown.contains(&format!("stop 2026-11-16 10:05 {line}")),
                "{shown:#?}"
            );
        }
    }

    #[test]
    fn urls_in_the_report_are_underlined_and_the_words_around_them_are_not() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(
            mail.path(),
            "b",
            done("opened https://github.com/o/r/pull/7 for review"),
        );
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 24);
        let (x, y) = pos(&terminal, "https://github.com/o/r/pull/7");
        let underlined = |x| {
            cell(&terminal, (x, y))
                .modifier
                .contains(Modifier::UNDERLINED)
        };
        assert!((x..x + 29).all(underlined));
        assert!(!underlined(x - 2), "opened");
        assert!(!underlined(x + 29), "the space after");
        assert!(!underlined(x + 30), "for");
    }

    #[test]
    fn a_long_report_wraps_at_words_and_is_cut_with_an_ellipsis_at_the_pane_bottom() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let words = "lorem ipsum dolor sit amet ".repeat(40);
        post(mail.path(), "b", Body::Note { text: words });
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 20), "b");
        let text: Vec<_> = shown
            .iter()
            .skip_while(|l| !l.starts_with("note "))
            .skip(1)
            .collect();
        assert!(text.len() > 2, "{shown:#?}");
        for line in &text[..text.len() - 1] {
            assert!(
                line.ends_with(['m', 't', 'r', 'l']),
                "breaks between words: {line:?}"
            );
        }
        assert!(text.last().unwrap().ends_with('…'), "{shown:#?}");
    }

    /// prs with a lead and the idle worker w, and the view on w.
    fn led_worker_world() -> (FakeHerdr, MemLedger) {
        let mut ledger = MemLedger::default();
        let mut lead = entry("lead-prs", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert("lead-prs".into(), lead);
        ledger.0.insert("w".into(), entry("w", Some("prs")));
        let herdr = FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(
                Some("lead-prs"),
                "w1:plead-prs",
                AgentStatus::Working,
            ))
            .with_raw_agent(agent(Some("w"), "w1:pw", AgentStatus::Idle));
        (herdr, ledger)
    }

    fn led_worker(mail: impl Fn(&std::path::Path)) -> (App, Instant) {
        let now = Instant::now();
        let (herdr, ledger) = led_worker_world();
        let dir = quiet_mail(&ledger);
        mail(dir.path());
        let mut app = app_with_mail(&herdr, &ledger, dir.path(), now);
        app.press(KeyCode::Down, now);
        (app, now)
    }

    #[test]
    fn the_detail_of_a_member_blocked_on_questions_gives_the_oldest_whom_it_waits_for_and_its_age()
    {
        let asked = humantime::format_rfc3339(SystemTime::now() - Duration::from_secs(42 * 60 + 5));
        let (mut app, now) = led_worker(|mail| {
            post(mail, "w", question("answered since"));
            post(mail, "w", Body::Answered {});
            post_at(mail, "w", &asked.to_string(), question("main or next?"));
            post(mail, "w", question("and which DB?"));
        });
        let asked = asked.to_string();
        let asked = format!("{} {}", &asked[..10], &asked[11..16]);

        let terminal = render_at(&app, now, 200, 24);
        let shown = pane_text(&terminal, "w");
        assert_eq!(
            shown[..4],
            [
                "blocked, question waiting 42m".to_string(),
                format!("question for lead-prs, waiting 42m since {asked}"),
                "1 more question after it".into(),
                "main or next?".into(),
            ],
            "{shown:#?}"
        );
        assert_eq!(at(&terminal, "question for").fg, ORANGE);

        let narrow = pane_text(&render_at(&app, now, 40, 40), "w").join(" ");
        let whole = format!(
            "question for lead-prs, waiting 42m since {asked} 1 more question after it main or next?"
        );
        let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(words(&narrow).contains(&whole), "{narrow}");

        // The selected row's highlight covers the glyph's own colour.
        app.press(KeyCode::Up, now);
        let unselected = render_at(&app, now, 200, 24);
        assert_eq!(at(&unselected, "⚠ w").fg, Color::Yellow);
    }

    #[test]
    fn a_working_members_question_is_not_shown_as_what_blocks_it() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", question("which base?"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        app.press(KeyCode::Down, now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "a");
        assert_eq!(shown[0], "working, question waiting 0m", "{shown:#?}");
        assert!(
            !shown.iter().any(|l| l.starts_with("question for")),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_question_longer_than_the_detail_scrolls_to_its_end_and_back_beside_or_under_the_list() {
        let (mut app, now) = led_worker(|mail| {
            let long: Vec<String> = (0..60).map(|n| format!("line {n}.")).collect();
            post(mail, "w", question(&long.join("\n")));
        });
        for width in [120, 50] {
            let shown = |app: &App| lines(&render_at(app, now, width, 20)).join("\n");
            let first = shown(&app);
            assert!(first.contains("question for lead-prs"), "{width}: {first}");
            assert!(first.contains("J/K scroll"), "{width}: {first}");
            let mut seen = first.clone();
            for _ in 0..30 {
                app.press(KeyCode::PageDown, now);
                seen += &shown(&app);
            }
            for n in 0..60 {
                assert!(seen.contains(&format!("line {n}.")), "{width}: no line {n}");
            }
            let last = shown(&app);
            assert!(last.contains("pane w1:tw/w1:pw"), "{width}: {last}");
            for _ in 0..30 {
                app.press(KeyCode::Char('K'), now);
                shown(&app);
            }
            assert_eq!(shown(&app), first, "{width}");
        }

        app.press(KeyCode::Char('J'), now);
        app.press(KeyCode::Up, now);
        app.press(KeyCode::Down, now);
        let again = lines(&render_at(&app, now, 120, 20)).join("\n");
        assert!(again.contains("question for lead-prs"), "{again}");
    }

    #[test]
    fn a_new_question_opens_at_its_start_and_the_same_one_keeps_its_scroll() {
        let long = |what: &str| {
            let lines: Vec<String> = (0..60).map(|n| format!("{what} {n}.")).collect();
            question(&lines.join("\n"))
        };
        let (herdr, ledger) = led_worker_world();
        let (mail, now) = (quiet_mail(&ledger), Instant::now());
        let mail = mail.path();
        post(mail, "w", long("first"));
        let mut app = app_with_mail(&herdr, &ledger, mail, now);
        app.press(KeyCode::Down, now);
        let shown = |app: &App| lines(&render_at(app, now, 120, 20)).join("\n");
        assert!(shown(&app).contains("question for lead-prs"));
        app.press(KeyCode::PageDown, now);
        let scrolled = shown(&app);
        assert!(!scrolled.contains("question for lead-prs"), "{scrolled}");

        refresh_with_mail(&mut app, &herdr, &ledger, mail, now);
        assert!(!shown(&app).contains("question for lead-prs"));

        post(mail, "w", Body::Answered {});
        refresh_with_mail(&mut app, &herdr, &ledger, mail, now);
        shown(&app);
        post(mail, "w", long("second"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail, now);

        let second = shown(&app);
        assert!(second.contains("question for lead-prs"), "{second}");
        assert!(second.contains("second 0."), "{second}");

        app.press(KeyCode::PageDown, now);
        assert!(!shown(&app).contains("question for lead-prs"));
        post(mail, "w", Body::Answered {});
        post(mail, "w", long("third"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail, now);
        let third = shown(&app);
        assert!(third.contains("question for lead-prs"), "{third}");
        assert!(third.contains("third 0."), "{third}");
    }

    #[test]
    fn a_selected_stray_shows_its_pane_tab_cwd_and_title() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        for _ in 0..4 {
            assert!(app.press(KeyCode::Down, now).is_none());
        }
        let shown = pane_text(&render_at(&app, now, 120, 24), "stray");
        assert_eq!(
            shown[..4],
            [
                "pane w2:p7",
                "tab w2:t7",
                "cwd /src/elsewhere",
                "title poking around"
            ],
        );
        assert!(shown[4..].iter().all(String::is_empty), "{shown:#?}");
    }

    #[test]
    fn moving_the_selection_redraws_the_pane_without_asking_herdr() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "a", done("a's work"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert!(pane_text(&render_at(&app, now, 120, 24), "b")[0] == "blocked");

        assert!(app.press(KeyCode::Down, now).is_none(), "no read, no focus");

        let shown = pane_text(&render_at(&app, now, 120, 24), "a");
        assert_eq!(shown[0], "working");
        assert!(shown.contains(&"a's work".to_string()), "{shown:#?}");
    }

    #[test]
    fn a_report_the_pane_has_shown_is_still_printed_by_a_later_reports() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("shipped it"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");
        assert!(shown.contains(&"shipped it".to_string()), "{shown:#?}");
        let filter = report::Filter {
            names: &[],
            herd: None,
            all: false,
            since: None,
            tail: None,
        };
        let printed = FileMailboxes::at(mail.path())
            .reports(&ledger, &filter)
            .unwrap();
        assert!(
            printed.lines.iter().any(|l| l.contains("shipped it")),
            "{:#?}",
            printed.lines
        );
    }

    #[test]
    fn a_url_in_brackets_is_underlined_without_its_closing_punctuation() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("see (https://x.y/z)."));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 24);
        let (x, y) = pos(&terminal, "https://x.y/z");
        let underlined = |x| {
            cell(&terminal, (x, y))
                .modifier
                .contains(Modifier::UNDERLINED)
        };
        assert!((x..x + 13).all(underlined));
        assert!(!underlined(x - 1), "(");
        assert!(!underlined(x + 13), ")");
    }

    #[test]
    fn tabs_in_a_report_draw_as_spaces() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("key\tvalue"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shown = pane_text(&render_at(&app, now, 120, 24), "b");
        assert!(shown.contains(&"key    value".to_string()), "{shown:#?}");
    }

    #[test]
    fn with_nothing_selected_there_is_no_detail_box() {
        let app = App::new(Options::default(), truecolor());
        let now = Instant::now();
        let terminal = render_at(&app, now, 120, 20);
        assert!(
            !lines(&terminal)[2].contains("╭─"),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn a_retired_row_names_its_retirement_time_without_widening_live_panels() {
        let (herdr, mut ledger, now) = (herdr(), ledger(), Instant::now());
        ledger.0.get_mut("done-1").unwrap().retired_at = Some("2026-11-17T08:00:00Z".into());
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('a')], &herdr, &ledger);
        let terminal = render_at(&app, now, 160, 30);
        let shown = lines(&terminal);
        let row = |name: &str| {
            shown
                .iter()
                .find(|l| l.contains(&format!(" {name} ")))
                .unwrap_or_else(|| panic!("{name} in {shown:#?}"))
                .clone()
        };
        let retired = shown.iter().position(|l| l.contains(" done-1 ")).unwrap();
        assert_eq!(
            shown[retired - 1..=retired],
            [
                "││   NAME    STATUS                                 PR  BRANCH  PANE      ││                                                                                  ││",
                "││ · done-1  retired 2026-11-17T08:00:00Z               -       w1:pdone-1││                                                                                  ││",
            ]
        );
        assert!(
            row("⚠ b").contains("⚠ b       blocked               -       w1:tb"),
            "{shown:#?}"
        );
    }

    /// `done-1` retired at `retired_at`, its pane still live in herdr and
    /// seen going from idle to working at `t0`; the retired list shown.
    fn retired_but_running(retired_at: Option<&str>, t0: Instant) -> App {
        let mut ledger = ledger();
        ledger.0.get_mut("done-1").unwrap().retired_at = retired_at.map(str::to_string);
        let herdr = herdr().with_raw_agent(agent(Some("done-1"), "w1:pdone-1", AgentStatus::Idle));
        let mut app = app(&herdr, &ledger, t0);
        press(&mut app, &[KeyCode::Char('a')], &herdr, &ledger);
        herdr.set_status("done-1", AgentStatus::Working);
        herdr.set_status("a", AgentStatus::Done);
        refresh(&mut app, &herdr, &ledger, t0);
        app
    }

    #[test]
    fn a_retired_row_shows_no_live_glyph_or_time_while_its_pane_still_runs() {
        let t0 = Instant::now();
        let app = retired_but_running(Some("2026-11-17T08:00:00Z"), t0);
        let terminal = render_at(&app, t0 + Duration::from_secs(61 * 60), 120, 30);
        let shown = lines(&terminal);
        let row = |name: &str| {
            shown
                .iter()
                .find(|l| l.contains(&format!(" {name} ")))
                .unwrap_or_else(|| panic!("{name} in {shown:#?}"))
                .clone()
        };
        assert!(
            row("done-1").contains("· done-1  retired 2026-11-17T08:00:00Z               -"),
            "{shown:#?}"
        );
        let glyph = glyph(&terminal, "done-1");
        assert!(glyph.modifier.contains(Modifier::DIM), "{glyph:?}");
        assert!(
            row("a").contains("✓ a       done     for 1h       -"),
            "{shown:#?}"
        );
    }

    #[test]
    fn a_selected_retired_member_reads_retired_with_its_time_in_the_detail_pane() {
        for (retired_at, status) in [
            (Some("2026-11-17T08:00:00Z"), "retired 2026-11-17T08:00:00Z"),
            (None, "retired"),
        ] {
            let t0 = Instant::now();
            let mut app = retired_but_running(retired_at, t0);
            for _ in 0..4 {
                app.press(KeyCode::Down, t0);
            }
            let shown = pane_text(
                &render_at(&app, t0 + Duration::from_secs(120), 120, 24),
                "done-1",
            );
            assert_eq!(shown[0], status, "{shown:#?}");
        }
    }

    #[test]
    fn a_live_members_detail_reads_its_status_and_time() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        herdr.set_status("b", AgentStatus::Idle);
        refresh(&mut app, &herdr, &ledger, t0);
        let shown = pane_text(
            &render_at(&app, t0 + Duration::from_secs(180), 120, 24),
            "b",
        );
        assert_eq!(shown[0], "idle for 3m", "{shown:#?}");
    }

    #[test]
    fn a_selected_retired_member_shows_its_report_and_stop() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "done-1", "2026-11-16T10:05:00Z", stop());
        post_at(
            mail.path(),
            "done-1",
            "2026-11-16T10:06:00Z",
            done("merged #120"),
        );
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let request = app.press(KeyCode::Char('a'), now).unwrap();
        app.apply(
            serve_in(
                request,
                &herdr,
                MemAuthority::new(ledger.clone()),
                &dirs(mail.path()),
            ),
            now,
        )
        .unwrap();
        for _ in 0..4 {
            app.press(KeyCode::Down, now);
        }
        let shown = pane_text(&render_at(&app, now, 120, 24), "done-1");
        assert!(
            shown.contains(&"stop 2026-11-16 10:05 finished".to_string()),
            "{shown:#?}"
        );
        assert!(shown.contains(&"merged #120".to_string()), "{shown:#?}");
    }

    #[test]
    fn a_url_keeps_a_closing_paren_it_opened() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post(mail.path(), "b", done("(see https://w.org/Foo_(bar))"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let terminal = render_at(&app, now, 120, 24);
        let (x, y) = pos(&terminal, "https://w.org/Foo_(bar)");
        let underlined = |x| {
            cell(&terminal, (x, y))
                .modifier
                .contains(Modifier::UNDERLINED)
        };
        assert!((x..x + 23).all(underlined));
        assert!(!underlined(x + 23), "the outer )");
    }

    #[test]
    fn tabs_draw_as_spaces_on_every_pane_line() {
        let (mut herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut stray = agent(None, "w2:p8", AgentStatus::Idle);
        stray.title = Some("build\tlogs".into());
        herdr = herdr.with_raw_agent(stray);
        let mut app = app(&herdr, &ledger, now);
        press(&mut app, &[KeyCode::Char('x')], &herdr, &ledger);
        for _ in 0..5 {
            app.press(KeyCode::Down, now);
        }
        let shown = pane_text(&render_at(&app, now, 120, 24), "stray");
        assert!(
            shown.contains(&"title build    logs".to_string()),
            "{shown:#?}"
        );
    }

    /// The ticker's two rows, between its borders above the footer.
    fn ticker(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let shown = text(terminal);
        shown[shown.len() - 5..shown.len() - 3].to_vec()
    }

    fn render_ticker(app: &App, now: Instant) -> Terminal<TestBackend> {
        render_at(app, now, 72, 20)
    }

    #[test]
    fn the_ticker_shows_the_two_newest_events_across_mailboxes_newest_first() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", question("old"));
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:06:00Z",
            question("which base?\nmore"),
        );
        post_at(mail.path(), "a", "2026-11-16T10:07:00Z", done("shipped"));
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(
            ticker(&terminal),
            ["10:07 a done shipped", "10:06 c question which base?"]
        );
        assert_eq!(at(&terminal, "done shipped").fg, Color::Green);
        assert_eq!(at(&terminal, "question which").fg, ORANGE);
        assert_eq!(at(&terminal, "10:07").fg, Color::Reset);
    }

    #[test]
    fn the_ticker_colors_handoffs_purple_notes_grey_and_stops_dim() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            Body::Handoff {
                text: "over".into(),
            },
        );
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:06:00Z",
            Body::Note { text: "fyi".into() },
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(at(&terminal, "handoff over").fg, PURPLE);
        assert_eq!(at(&terminal, "note fyi").fg, GREY_VIOLET);
        post_at(mail.path(), "c", "2026-11-16T10:07:00Z", stop());
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert!(
            at(&terminal, "stop finished")
                .modifier
                .contains(Modifier::DIM)
        );
    }

    #[test]
    fn the_ticker_cuts_an_event_to_the_width_with_an_ellipsis() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:07:00Z",
            done("abcdefghijklmnopqrstuvwxyz"),
        );
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(
            ticker(&render_at(&app, now, 40, 20))[0],
            "10:07 a done abcdefghijklmnopqrst…"
        );
    }

    #[test]
    fn the_ticker_leaves_out_starts_and_paused_stops_but_shows_finished_and_failed() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let stopped = |shells, error: Option<&str>| {
            Body::Stop(report::Stop {
                background: report::Tally::Known(report::Background {
                    shells,
                    ..Default::default()
                }),
                crons: report::Tally::Known(0),
                error: error.map(str::to_string),
                window: None,
                context: None,
                limit: None,
                session: None,
            })
        };
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", stopped(0, None));
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:06:00Z",
            stopped(0, Some("rate_limit")),
        );
        post_at(mail.path(), "a", "2026-11-16T10:07:00Z", stopped(1, None));
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:08:00Z",
            Body::Start { resumed: false },
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(
            ticker(&terminal),
            ["10:06 c stop failed rate_limit", "10:05 a stop finished"]
        );
    }

    #[test]
    fn the_ticker_leaves_out_subagent_starts_and_stops() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let reviewer = report::Subagent {
            id: "a1f".into(),
            agent_type: "reviewer".into(),
            description: None,
            session: None,
            meta: None,
        };
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            Body::Blocked { reason: None },
        );
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:06:00Z",
            Body::SubagentStart(reviewer.clone()),
        );
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:07:00Z",
            Body::SubagentStop(reviewer),
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(ticker(&terminal), ["10:05 a blocked", ""]);
    }

    #[test]
    fn the_ticker_names_herdrs_blocked_and_gone() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            Body::Blocked { reason: None },
        );
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:06:00Z",
            Body::Gone {
                pane: None,
                tab: None,
                workspace: None,
            },
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(ticker(&terminal), ["10:06 c gone", "10:05 a blocked"]);
    }

    #[test]
    fn the_ticker_leaves_out_a_gone_a_move_retracted() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let gone = || Body::Gone {
            pane: None,
            tab: Some("w1:t1".into()),
            workspace: None,
        };
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", gone());
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", Body::Moved {});
        post_at(mail.path(), "c", "2026-11-16T10:06:00Z", gone());
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(ticker(&terminal), ["10:06 c gone", ""]);
    }

    #[test]
    fn the_ticker_leaves_out_retired_members() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", done("mine"));
        post_at(
            mail.path(),
            "done-1",
            "2026-11-16T10:06:00Z",
            done("left behind"),
        );
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        press_with_mail(&mut app, KeyCode::Char('a'), &herdr, &ledger, mail.path());
        assert_eq!(ticker(&render_ticker(&app, now)), ["10:05 a done mine", ""]);
    }

    fn press_with_mail(
        app: &mut App,
        key: KeyCode,
        herdr: &FakeHerdr,
        ledger: &MemLedger,
        mailboxes: &std::path::Path,
    ) {
        let now = Instant::now();
        let request = app.press(key, now).unwrap();
        app.apply(
            serve_in(
                request,
                herdr,
                MemAuthority::new(ledger.clone()),
                &dirs(mailboxes),
            ),
            now,
        )
        .unwrap();
    }

    #[test]
    fn an_event_arriving_while_open_is_bold_for_one_read_then_normal() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", done("before"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let bold = |app: &App, needle| {
            at(&render_ticker(app, now), needle)
                .modifier
                .contains(Modifier::BOLD)
        };
        assert!(!bold(&app, "10:05"), "shown on opening, so not new");
        post_at(mail.path(), "c", "2026-11-16T10:06:00Z", note("arrived"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        assert!(bold(&app, "10:06"));
        assert!(bold(&app, "note arrived"));
        assert!(!bold(&app, "10:05"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        assert!(!bold(&app, "10:06"));
        assert!(!bold(&app, "note arrived"));
    }

    fn note(text: &str) -> Body {
        Body::Note { text: text.into() }
    }

    #[test]
    fn a_report_the_ticker_has_shown_is_still_printed_by_a_later_reports() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", done("shipped"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        assert_eq!(ticker(&render_ticker(&app, now))[0], "10:05 a done shipped");
        let filter = report::Filter {
            names: &[],
            herd: None,
            all: false,
            since: None,
            tail: None,
        };
        let printed = FileMailboxes::at(mail.path())
            .reports(&ledger, &filter)
            .unwrap();
        assert!(
            printed.lines.iter().any(|l| l.contains("shipped")),
            "{:#?}",
            printed.lines
        );
    }

    #[test]
    fn below_16_rows_the_ticker_is_hidden() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", done("shipped"));
        let app = app_with_mail(&herdr, &ledger, mail.path(), now);
        let shows = |height| {
            lines(&render_at(&app, now, 72, height))
                .iter()
                .any(|l| l.contains("10:05 a done shipped"))
        };
        assert!(!shows(15));
        assert!(shows(16));
    }

    #[test]
    fn the_ticker_leaves_out_stops_with_unknown_background_work_or_crons() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        let unknown = report::Unknown::Unknown;
        let stopped = |background, crons| {
            Body::Stop(report::Stop {
                background,
                crons,
                window: None,
                error: None,
                context: None,
                limit: None,
                session: None,
            })
        };
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", done("before"));
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:06:00Z",
            stopped(report::Tally::Unknown(unknown), report::Tally::Known(0)),
        );
        post_at(
            mail.path(),
            "c",
            "2026-11-16T10:07:00Z",
            stopped(
                report::Tally::Known(report::Background::default()),
                report::Tally::Unknown(unknown),
            ),
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(ticker(&terminal), ["10:05 a done before", ""]);
    }

    #[test]
    fn an_event_stamped_before_one_already_shown_is_still_bold_on_arrival() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "c", "2026-11-16T10:08:00Z", done("first in"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:07:30Z",
            note("landed late"),
        );
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        let terminal = render_ticker(&app, now);
        assert_eq!(
            ticker(&terminal),
            ["10:08 c done first in", "10:07 a note landed late"]
        );
        assert!(
            at(&terminal, "note landed")
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(
            !at(&terminal, "done first")
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn events_stamped_alike_put_the_later_written_on_top() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            note("written first"),
        );
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            note("written second"),
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(
            ticker(&terminal),
            ["10:05 a note written second", "10:05 a note written first"]
        );
    }

    #[test]
    fn a_later_event_stamped_like_one_already_shown_is_bold_on_arrival() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", note("seen"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", note("arrived"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        let terminal = render_ticker(&app, now);
        assert_eq!(
            ticker(&terminal),
            ["10:05 a note arrived", "10:05 a note seen"]
        );
        assert!(
            at(&terminal, "note arrived")
                .modifier
                .contains(Modifier::BOLD)
        );
        assert!(!at(&terminal, "note seen").modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn a_recreated_mailboxs_new_events_are_bold_on_arrival() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", note("old"));
        let mut app = app_with_mail(&herdr, &ledger, mail.path(), now);
        std::fs::remove_file(mail.path().join("a/mailbox.jsonl")).unwrap();
        post(mail.path(), "a", Body::Start { resumed: false });
        post_at(mail.path(), "a", "2026-11-16T11:00:00Z", note("brand new"));
        refresh_with_mail(&mut app, &herdr, &ledger, mail.path(), now);
        let terminal = render_ticker(&app, now);
        assert_eq!(ticker(&terminal)[0], "11:00 a note brand new");
        assert!(
            at(&terminal, "note brand new")
                .modifier
                .contains(Modifier::BOLD)
        );
    }

    #[test]
    fn events_stamped_alike_across_members_sort_by_member_name() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(mail.path(), "b", "2026-11-16T10:04:00Z", note("earlier"));
        post_at(mail.path(), "b", "2026-11-16T10:05:00Z", note("from b"));
        post_at(mail.path(), "a", "2026-11-16T10:05:00Z", note("from a"));
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(
            ticker(&terminal),
            ["10:05 a note from a", "10:05 b note from b"]
        );
    }

    #[test]
    fn the_ticker_shows_a_reports_first_non_blank_line() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mail = quiet_mail(&ledger);
        post_at(
            mail.path(),
            "a",
            "2026-11-16T10:05:00Z",
            done("\n  \nshipped\nmore"),
        );
        let terminal = render_ticker(&app_with_mail(&herdr, &ledger, mail.path(), now), now);
        assert_eq!(ticker(&terminal)[0], "10:05 a done shipped");
    }

    /// The view's dirs, run in `pane`.
    fn shepherd_dirs(pane: Option<&str>) -> Dirs {
        Dirs {
            view_pane: pane.map(|pane| ViewPane {
                pane: pane.into(),
                cwd: "/repo".into(),
                env: vec![],
            }),
            ..nowhere()
        }
    }

    fn press_shepherd(app: &mut App, herdr: &FakeHerdr, ledger: &MemLedger, dirs: &Dirs) -> String {
        let now = Instant::now();
        let request = app.press(KeyCode::Char('s'), now).unwrap();
        app.apply(
            serve_in(request, herdr, MemAuthority::new(ledger.clone()), dirs),
            now,
        )
        .unwrap();
        lines(&render_tall(app, now)).concat()
    }

    fn press_layout(app: &mut App, herdr: &FakeHerdr, ledger: &MemLedger, dirs: &Dirs) -> String {
        let now = Instant::now();
        let request = app.press(KeyCode::Char('v'), now).unwrap();
        app.apply(
            serve_in(request, herdr, MemAuthority::new(ledger.clone()), dirs),
            now,
        )
        .unwrap();
        lines(&render_tall(app, now)).concat()
    }

    /// The view's dirs, run in a pane sharing tab `w1:t1` with the live
    /// shepherd's `w1:p1`, with config.toml holding `config`.
    fn beside_shepherd(state: &std::path::Path, config: &str) -> (FakeHerdr, Dirs) {
        let herdr = herdr().with_live_agent(Some("shepherd"), None, "w1:p1");
        herdr.add_tab("w1", "shepherd", std::path::Path::new("/repo"), true);
        let view = herdr.split("w1:t1", std::path::Path::new("/repo"));
        let path = state.join("config.toml");
        std::fs::write(&path, config).unwrap();
        let dirs = Dirs {
            config: path,
            ..shepherd_dirs(Some(&view))
        };
        (herdr, dirs)
    }

    #[test]
    fn v_switches_the_shepherd_between_the_layouts_and_saves_each_keeping_the_rest() {
        let (ledger, now) = (ledger(), Instant::now());
        let state = tempfile::tempdir().unwrap();
        let (herdr, dirs) = beside_shepherd(state.path(), "context_window = 1000000\n");
        let mut app = app(&herdr, &ledger, now);

        let shown = press_layout(&mut app, &herdr, &ledger, &dirs);

        let [dock] = herdr.docks().try_into().unwrap();
        assert_eq!((dock.pane.as_str(), dock.side), ("w1:p1", Side::Below));
        assert!(shown.contains("switched to stacked"), "{shown}");
        assert_eq!(
            std::fs::read_to_string(&dirs.config).unwrap(),
            "context_window = 1000000\n\n[view]\nlayout = \"stacked\"\n"
        );

        press_layout(&mut app, &herdr, &ledger, &dirs);

        assert_eq!(herdr.docks()[1].side, Side::Left);
        assert_eq!(
            crate::config::view_layout(&dirs.config),
            (crate::view_pane::Layout::SideBySide, None)
        );
        assert!(herdr.started().is_empty());
        assert!(herdr.focused().is_empty());
        assert_eq!(herdr.tabs().len(), 1);
        assert!(!app.quit());
    }

    #[test]
    fn v_with_no_shepherd_in_the_views_tab_changes_nothing_and_says_why() {
        let (ledger, now) = (ledger(), Instant::now());
        let herdr = herdr().with_live_agent(Some("shepherd"), None, "w1:p1");
        herdr.add_tab("w1", "shepherd", std::path::Path::new("/repo"), true);
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);
        let state = tempfile::tempdir().unwrap();
        let config = state.path().join("config.toml");
        let dirs = Dirs {
            config: config.clone(),
            ..shepherd_dirs(Some(&view))
        };
        let mut app = app(&herdr, &ledger, now);

        let shown = press_layout(&mut app, &herdr, &ledger, &dirs);

        assert!(shown.contains("isn't in the view's tab"), "{shown}");
        assert_eq!(herdr.mutations(), 0);
        assert!(!config.exists());
    }

    #[test]
    fn v_when_herdr_fails_part_way_names_the_error_saves_nothing_and_keeps_running() {
        let (ledger, now) = (ledger(), Instant::now());
        let state = tempfile::tempdir().unwrap();
        let (mut herdr, dirs) = beside_shepherd(state.path(), "");
        herdr.unmoved = Some((2, "not_found".into()));
        let mut app = app(&herdr, &ledger, now);

        let shown = press_layout(&mut app, &herdr, &ledger, &dirs);

        assert!(shown.contains("back beside"), "{shown}");
        assert!(shown.contains("s focuses it"), "{shown}");
        assert_eq!(std::fs::read_to_string(&dirs.config).unwrap(), "");
        assert!(!app.quit());
    }

    #[test]
    fn v_when_the_swap_fails_names_the_error_saves_nothing_and_keeps_running() {
        let (ledger, now) = (ledger(), Instant::now());
        let state = tempfile::tempdir().unwrap();
        let config = "context_window = 1000000\n\n[view]\nlayout = \"stacked\"\n";
        let (mut herdr, dirs) = beside_shepherd(state.path(), config);
        herdr.fail_swap = true;
        let mut app = app(&herdr, &ledger, now);

        let shown = press_layout(&mut app, &herdr, &ledger, &dirs);

        assert!(shown.contains("press v to try again"), "{shown}");
        let [dock] = herdr.docks().try_into().unwrap();
        assert_eq!(dock.side, Side::Left);
        assert_eq!(std::fs::read_to_string(&dirs.config).unwrap(), config);
        assert!(!app.quit());
    }

    #[test]
    fn the_footer_lists_v_for_the_layout() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render_at(&app(&herdr, &ledger, now), now, 100, 14);
        assert_eq!(at(&terminal, "v layout").fg, LIGHT_ORANGE);
        assert!(pos(&terminal, "v layout").0 < pos(&terminal, "s shepherd").0);
    }

    #[test]
    fn s_focuses_a_live_shepherd_and_starts_nothing() {
        let (ledger, now) = (ledger(), Instant::now());
        let herdr = herdr().with_live_agent(Some("shepherd"), None, "w1:ps");
        let mut app = app(&herdr, &ledger, now);

        let shown = press_shepherd(&mut app, &herdr, &ledger, &shepherd_dirs(Some("w1:pv")));

        assert_eq!(herdr.focused(), ["w1:ps"]);
        assert_eq!(herdr.mutations(), 0);
        assert!(shown.contains("s: shepherd, live in w1:ps"), "{shown}");
    }

    /// Herd `caelumwise` names `shepherd-caelum` and `loopherd-cards` the
    /// default; each has a member, and `c` is in no herd.
    struct TwoShepherds {
        root: tempfile::TempDir,
        ledger: MemLedger,
    }

    fn two_shepherds() -> TwoShepherds {
        let root = config_dir(
            &[
                (
                    "caelumwise",
                    "repo = \"/src/caelum\"\nshepherd = \"caelum\"\n",
                ),
                ("loopherd-cards", "repo = \"/src/cards\"\n"),
            ],
            None,
        );
        let mut ledger = MemLedger::default();
        for e in [
            entry("cw-1", Some("caelumwise")),
            entry("lc-1", Some("loopherd-cards")),
            entry("c", None),
        ] {
            ledger.0.insert(e.name.clone(), e);
        }
        TwoShepherds { root, ledger }
    }

    impl TwoShepherds {
        /// The view in pane `view`, its workspace at `cwd`.
        fn dirs(&self, view: Option<&str>, cwd: &str) -> Dirs {
            Dirs {
                herds: herd::Paths::under(self.root.path()),
                cwd: cwd.into(),
                ..shepherd_dirs(view)
            }
        }

        /// What `s` shows with `member`'s row selected.
        fn press_s(&self, herdr: &FakeHerdr, member: &str, dirs: &Dirs) -> String {
            let now = Instant::now();
            let mut app = app_in(self.root.path(), herdr, &self.ledger, now);
            select_member(&mut app, member, now);
            let request = app.press(KeyCode::Char('s'), now).unwrap();
            let authority = MemAuthority::new(self.ledger.clone()).herds_in(self.root.path());
            app.apply(serve_in(request, herdr, authority, dirs), now)
                .unwrap();
            lines(&render_tall(&app, now)).concat()
        }
    }

    fn both_shepherds_live() -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main"), ("w7", "caelum")])
            .with_live_agent(Some("shepherd"), None, "w1:p5")
            .with_live_agent(Some("shepherd-caelum"), None, "w7:pZ")
    }

    #[test]
    fn s_focuses_the_shepherd_the_selected_rows_herd_names() {
        let world = two_shepherds();
        let herdr = both_shepherds_live();
        let dirs = world.dirs(Some("w1:pv"), "/src/cards");

        let shown = world.press_s(&herdr, "cw-1", &dirs);

        assert_eq!(herdr.focused(), ["w7:pZ"]);
        assert!(
            shown.contains("s: shepherd-caelum, live in w7:pZ"),
            "{shown}"
        );

        let shown = world.press_s(&herdr, "lc-1", &dirs);

        assert_eq!(herdr.focused(), ["w7:pZ", "w1:p5"]);
        assert!(shown.contains("s: shepherd, live in w1:p5"), "{shown}");
        assert_eq!(herdr.mutations(), 0);
    }

    #[test]
    fn s_on_a_row_in_no_herd_brings_up_the_shepherd_of_the_herds_the_views_cwd_holds() {
        let world = two_shepherds();
        let herdr = both_shepherds_live();

        let shown = world.press_s(&herdr, "c", &world.dirs(None, "/src/caelum/docs"));

        assert_eq!(herdr.focused(), ["w7:pZ"]);
        assert!(
            shown.contains("s: shepherd-caelum, live in w7:pZ"),
            "{shown}"
        );
    }

    #[test]
    fn s_on_a_row_in_no_herd_with_a_cwd_no_herd_holds_brings_up_the_default() {
        let world = two_shepherds();
        let herdr = both_shepherds_live();

        let shown = world.press_s(&herdr, "c", &world.dirs(None, "/tmp"));

        assert_eq!(herdr.focused(), ["w1:p5"]);
        assert!(shown.contains("s: shepherd, live in w1:p5"), "{shown}");
    }

    #[test]
    fn s_with_the_herds_shepherd_not_live_starts_it_by_name_beside_the_view() {
        let world = two_shepherds();
        let herdr =
            FakeHerdr::new(&[("w1", "main")]).with_live_agent(Some("shepherd"), None, "w1:p5");
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);

        let shown = world.press_s(&herdr, "cw-1", &world.dirs(Some(&view), "/src/cards"));

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(split.from, view);
        let [started] = herdr.started().try_into().unwrap();
        assert_eq!(started.name, "shepherd-caelum");
        assert!(
            shown.contains(&format!("s: shepherd-caelum, started in {}", split.pane)),
            "{shown}"
        );
    }

    #[test]
    fn s_with_no_shepherd_starts_one_left_of_the_view_then_focuses_it() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);
        let dirs = shepherd_dirs(Some(&view));
        let mut app = app(&herdr, &ledger, now);

        let shown = press_shepherd(&mut app, &herdr, &ledger, &dirs);

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(
            (split.from.as_str(), split.side),
            (view.as_str(), Side::Left)
        );
        assert!(
            shown.contains(&format!("s: shepherd, started in {}", split.pane)),
            "{shown}"
        );
        let shown = press_shepherd(&mut app, &herdr, &ledger, &dirs);
        assert_eq!(herdr.started().len(), 1);
        assert_eq!(herdr.focused().last(), Some(&split.pane));
        assert!(
            shown.contains(&format!("s: shepherd, live in {}", split.pane)),
            "{shown}"
        );
    }

    #[test]
    fn s_with_the_layout_stacked_starts_the_shepherd_below_the_view() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);
        let state = tempfile::tempdir().unwrap();
        let config = state.path().join("config.toml");
        std::fs::write(&config, "[view]\nlayout = \"stacked\"\n").unwrap();
        let dirs = Dirs {
            config,
            ..shepherd_dirs(Some(&view))
        };
        let mut app = app(&herdr, &ledger, now);

        press_shepherd(&mut app, &herdr, &ledger, &dirs);

        let [split] = herdr.splits().try_into().unwrap();
        assert_eq!(
            (split.from.as_str(), split.side),
            (view.as_str(), Side::Below)
        );
    }

    #[test]
    fn s_in_a_popup_focuses_a_live_shepherd() {
        let (ledger, now) = (ledger(), Instant::now());
        let herdr = herdr().with_live_agent(Some("shepherd"), None, "w1:ps");
        let mut app = app(&herdr, &ledger, now);

        let shown = press_shepherd(&mut app, &herdr, &ledger, &shepherd_dirs(None));

        assert_eq!(herdr.focused(), ["w1:ps"]);
        assert_eq!(herdr.mutations(), 0);
        assert!(shown.contains("s: shepherd, live in w1:ps"), "{shown}");
    }

    #[test]
    fn while_the_shepherd_comes_up_a_second_s_is_ignored_and_q_waits_for_it() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);
        let dirs = shepherd_dirs(Some(&view));
        let mut app = app(&herdr, &ledger, now);
        let request = app.press(KeyCode::Char('s'), now).unwrap();

        assert!(app.press(KeyCode::Char('s'), now).is_none());
        app.press(KeyCode::Char('q'), now);
        assert!(!app.quit());
        let shown = text(&render_tall(&app, now)).concat();
        assert!(
            shown.contains("quitting once the shepherd is up"),
            "{shown}"
        );

        app.apply(
            serve_in(request, &herdr, MemAuthority::new(ledger.clone()), &dirs),
            now,
        )
        .unwrap();
        assert!(app.quit());
        assert_eq!(herdr.started().len(), 1);
    }

    #[test]
    fn capital_s_does_nothing() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);
        let before = app.options;

        assert!(app.press(KeyCode::Char('S'), now).is_none());

        assert_eq!(app.options, before);
        assert!(!app.quit());
        let shown = text(&render_tall(&app, now)).concat();
        assert!(!shown.contains("bringing up the shepherd"), "{shown}");
    }

    #[test]
    fn s_in_a_popup_with_no_shepherd_says_to_open_the_view_as_a_pane() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, now);

        let shown = press_shepherd(&mut app, &herdr, &ledger, &shepherd_dirs(None));

        assert_eq!(herdr.mutations(), 0);
        assert!(
            shown.contains("s: shepherd, not live; open the view as a pane to start it"),
            "{shown}"
        );
    }

    #[test]
    fn the_footer_lists_s_for_the_shepherd_after_the_toggles() {
        let (herdr, ledger, now) = (herdr(), ledger(), Instant::now());
        let terminal = render_at(&app(&herdr, &ledger, now), now, 100, 14);
        assert_eq!(at(&terminal, "s shepherd").fg, LIGHT_ORANGE);
        assert!(pos(&terminal, "a all").0 < pos(&terminal, "s shepherd").0);
    }

    #[test]
    fn while_the_shepherd_comes_up_the_view_says_so_not_that_herdr_is_slow() {
        let (herdr, ledger, t0) = (herdr(), ledger(), Instant::now());
        let mut app = app(&herdr, &ledger, t0);
        app.press(KeyCode::Char('s'), t0);
        app.tick(t0 + POLL);

        let shown = text(&render_tall(&app, t0 + POLL * 5)).concat();

        assert!(shown.contains("bringing up the shepherd"), "{shown}");
        assert!(!shown.contains("hasn't answered"), "{shown}");
    }

    /// Herd `prs` with lead `prs-lead` and workers `lh-1` and `lh-2`, each
    /// worker on its own branch of a repo of its own.
    struct GateWorld {
        root: tempfile::TempDir,
        _repos: Vec<tempfile::TempDir>,
        ledger: MemLedger,
        /// Each worker's branch head.
        heads: BTreeMap<String, String>,
    }

    fn gate_world() -> GateWorld {
        let root = config_dir(&[("prs", "repo = \"/r\"\n")], None);
        let mut ledger = MemLedger::default();
        let mut lead = entry("prs-lead", Some("prs"));
        lead.role = Some(crate::ledger::Role::Lead);
        ledger.0.insert(lead.name.clone(), lead);
        let (mut repos, mut heads) = (vec![], BTreeMap::new());
        for name in ["lh-1", "lh-2"] {
            let repo = on(&format!("feat/{name}"));
            crate::worktree::testing::commit(repo.path(), name);
            heads.insert(name.into(), crate::worktree::testing::head(repo.path()));
            let mut worker = entry(name, Some("prs"));
            worker.repo = repo.path().into();
            worker.worktree = Some(repo.path().into());
            ledger.0.insert(name.into(), worker);
            repos.push(repo);
        }
        GateWorld {
            root,
            _repos: repos,
            ledger,
            heads,
        }
    }

    impl GateWorld {
        fn head(&self, name: &str) -> &str {
            &self.heads[name]
        }

        fn broker(&self, folder: &str) -> std::path::PathBuf {
            let dir = self.root.path().join("broker/prs-lead").join(folder);
            std::fs::create_dir_all(&dir).unwrap();
            dir
        }

        /// Asks the lead's broker to gate `rev` at `queued`, returning the request's id.
        fn queue(&self, rev: &str, queued: SystemTime) -> String {
            let nanos = queued.duration_since(SystemTime::UNIX_EPOCH).unwrap();
            let id = format!("{}-1", nanos.as_nanos());
            let request = format!(r#"{{"op":{{"gate":{{"rev":"{rev}"}}}}}}"#);
            std::fs::write(self.broker("requests").join(format!("{id}.json")), request).unwrap();
            id
        }

        fn start(&self, id: &str, started: SystemTime) {
            let mark = std::fs::File::create(self.broker("replies").join(format!("{id}.started")))
                .unwrap();
            mark.set_modified(started).unwrap();
        }

        /// The broker's answer to gating `sha`, finished at `finished`.
        fn answer(&self, sha: &str, queued: SystemTime, finished: SystemTime, passed: bool) {
            let id = self.queue(sha, queued);
            std::fs::remove_file(self.broker("requests").join(format!("{id}.json"))).unwrap();
            let (result, code) = if passed {
                ("pass", 0)
            } else {
                ("failed: x", 1)
            };
            let reply = format!(
                r#"{{"done":{{"out":"gate {sha} merged with origin/main 0abc: {result}","err":"","code":{code}}}}}"#
            );
            let path = self.broker("replies").join(format!("{id}.json"));
            std::fs::write(&path, reply).unwrap();
            std::fs::File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_modified(finished)
                .unwrap();
        }

        fn app(&self, herdr: &FakeHerdr, now: Instant) -> App {
            app_in(self.root.path(), herdr, &self.ledger, now)
        }

        /// The app with each worker started and then reporting done.
        fn app_reviewing(&self, herdr: &FakeHerdr, now: Instant) -> App {
            let mail = tempfile::tempdir().unwrap();
            for name in ["lh-1", "lh-2"] {
                post(mail.path(), name, Body::Start { resumed: false });
                post(mail.path(), name, done("PR open"));
            }
            app_in_with_mail(self.root.path(), herdr, &self.ledger, mail.path(), now)
        }
    }

    fn gate_herdr(lead: AgentStatus, workers: AgentStatus) -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")])
            .with_raw_agent(agent(Some("prs-lead"), "w1:pprs-lead", lead))
            .with_raw_agent(agent(Some("lh-1"), "w1:plh-1", workers))
            .with_raw_agent(agent(Some("lh-2"), "w1:plh-2", workers))
    }

    fn ago(secs: u64) -> SystemTime {
        SystemTime::now() - Duration::from_secs(secs)
    }

    /// The listed row of member `name`.
    fn member_row(terminal: &Terminal<TestBackend>, name: &str) -> String {
        let lines = lines(terminal);
        lines
            .iter()
            .find(|l| l.contains(&format!(" {name} ")) && !l.contains('╭'))
            .unwrap_or_else(|| panic!("no row {name} in {lines:#?}"))
            .clone()
    }

    fn select_member(app: &mut App, name: &str, now: Instant) {
        app.select(0);
        for _ in 0..10 {
            if app.selected_key == Some(Key::Member(name.into())) {
                return;
            }
            app.press(KeyCode::Down, now);
        }
        panic!("{name} is never selected");
    }

    fn minute(at: SystemTime) -> String {
        let stamp = humantime::format_rfc3339_seconds(at).to_string();
        format!("{} {}", &stamp[..10], &stamp[11..16])
    }

    /// lh-1's gate runs, then an unmatched sha and lh-2's wait in the lane.
    fn busy_lane(world: &GateWorld) -> (SystemTime, SystemTime) {
        let (queued, started) = (ago(13 * 60 + 30), ago(150));
        let id = world.queue(&world.head("lh-1")[..12], queued);
        world.start(&id, started);
        world.queue("ddd1234ffff", ago(11 * 60 + 30));
        world.queue(world.head("lh-2"), ago(6 * 60 + 30));
        (queued, started)
    }

    #[test]
    fn a_workers_row_shows_its_queued_or_running_gate_and_the_leads_row_the_lane() {
        let world = gate_world();
        busy_lane(&world);
        let now = Instant::now();

        let app = world.app(&gate_herdr(AgentStatus::Idle, AgentStatus::Done), now);

        let terminal = render_at(&app, now, 220, 30);
        assert!(
            member_row(&terminal, "lh-1").contains(" done · gate running 2m "),
            "{:#?}",
            lines(&terminal)
        );
        assert!(member_row(&terminal, "lh-2").contains(" done · gate queued (2nd), 6m "));
        assert!(
            member_row(&terminal, "prs-lead (lead)")
                .contains(" idle · gates: 1 running 2m, 2 queued, oldest 11m, unmatched ddd1234 ")
        );
        for worker in ["lh-1", "lh-2"] {
            assert!(!member_row(&terminal, worker).contains("ddd1234"));
        }
    }

    #[test]
    fn a_workers_reviewer_running_mark_follows_its_gate_text() {
        let world = gate_world();
        busy_lane(&world);
        let now = Instant::now();
        let mail = tempfile::tempdir().unwrap();
        post(mail.path(), "lh-1", done("https://github.com/o/r/pull/7"));
        post(
            mail.path(),
            "prs-lead",
            Body::SubagentStart(report::Subagent {
                id: "r1".into(),
                agent_type: "reviewer".into(),
                description: Some("Review PR 7".into()),
                session: Some("sess-prs-lead".into()),
                meta: None,
            }),
        );
        let herdr = gate_herdr(AgentStatus::Idle, AgentStatus::Done);

        let app = app_in_with_mail(world.root.path(), &herdr, &world.ledger, mail.path(), now);

        let terminal = render_at(&app, now, 220, 30);
        let rows = lines(&terminal);
        assert!(
            rows.iter()
                .any(|r| r
                    .contains(" lh-1             in review · gate running 2m · reviewer running ")),
            "{rows:#?}"
        );
    }

    #[test]
    fn a_herd_whose_members_all_wait_while_gates_are_open_says_it_waits_on_gates() {
        let world = gate_world();
        busy_lane(&world);
        let now = Instant::now();

        let waiting = world.app_reviewing(&gate_herdr(AgentStatus::Idle, AgentStatus::Done), now);
        let working = world.app(&gate_herdr(AgentStatus::Idle, AgentStatus::Working), now);

        let terminal = render_tall(&waiting, now);
        assert!(
            title_row(&terminal, "prs").starts_with("│╭ prs  waiting on gates"),
            "{:#?}",
            lines(&terminal)
        );
        assert!(
            title_row(&terminal, "prs").contains("waiting on lead: 2, oldest"),
            "{:#?}",
            lines(&terminal)
        );
        assert!(!title_row(&render_tall(&working, now), "prs").contains("waiting on gates"));
    }

    #[test]
    fn a_herd_with_a_member_blocked_on_a_dialog_does_not_say_it_waits_on_gates() {
        let world = gate_world();
        busy_lane(&world);
        let now = Instant::now();

        let app = world.app(&gate_herdr(AgentStatus::Idle, AgentStatus::Blocked), now);

        let terminal = render_tall(&app, now);
        assert!(
            !title_row(&terminal, "prs").contains("waiting on gates"),
            "{:#?}",
            lines(&terminal)
        );
    }

    #[test]
    fn the_detail_shows_a_workers_gate_with_its_times_and_the_leads_lane_in_order() {
        let world = gate_world();
        let (queued, started) = busy_lane(&world);
        let now = Instant::now();
        let mut app = world.app(&gate_herdr(AgentStatus::Idle, AgentStatus::Done), now);
        let (one, two) = (&world.head("lh-1")[..7], &world.head("lh-2")[..7]);

        select_member(&mut app, "lh-1", now);
        let worker = pane_text(&render_at(&app, now, 220, 30), "lh-1");
        select_member(&mut app, "prs-lead", now);
        let lead = pane_text(&render_at(&app, now, 220, 30), "prs-lead");

        let times = format!("queued {} · started {}", minute(queued), minute(started));
        assert!(
            worker
                .windows(2)
                .any(|w| w == [format!("gate {one} running 2m"), times.clone()]),
            "{worker:#?}"
        );
        let lane = [
            "gates".to_string(),
            format!("lh-1 {one} running 2m"),
            "ddd1234 queued (1st), 11m".into(),
            format!("lh-2 {two} queued (2nd), 6m"),
        ];
        assert!(lead.windows(4).any(|w| w == lane), "{lead:#?}");
    }

    #[test]
    fn a_finished_gate_shows_as_the_workers_last_result_and_leaves_the_lane() {
        let world = gate_world();
        let finished = ago(90);
        world.answer(world.head("lh-2"), ago(600), finished, true);
        world.answer(world.head("lh-1"), ago(600), finished, false);
        let now = Instant::now();
        let mut app = world.app(&gate_herdr(AgentStatus::Idle, AgentStatus::Done), now);
        let two = &world.head("lh-2")[..7];

        select_member(&mut app, "lh-2", now);
        let terminal = render_at(&app, now, 220, 30);

        let passed = format!("last gate {two} passed {}", minute(finished));
        assert!(
            pane_text(&terminal, "lh-2").contains(&passed),
            "{:#?}",
            lines(&terminal)
        );
        assert!(!member_row(&terminal, "lh-2").contains("gate"));
        assert!(!member_row(&terminal, "prs-lead (lead)").contains("gates"));
        assert!(!title_row(&terminal, "prs").contains("waiting on gates"));
        select_member(&mut app, "lh-1", now);
        let failed = pane_text(&render_at(&app, now, 220, 30), "lh-1");
        assert!(
            failed
                .iter()
                .any(|l| l.starts_with(&format!("last gate {} failed", &world.head("lh-1")[..7]))),
            "{failed:#?}"
        );
    }

    impl TwoShepherds {
        /// Reads into `app` as a poll at `now` does.
        fn poll(&self, app: &mut App, herdr: &FakeHerdr, now: Instant) {
            let request = app.request_read(now);
            let mail = quiet_mail(&self.ledger);
            let dirs = Dirs {
                local_mailboxes: mail.path().into(),
                watch_locks: WatchLocks::in_dir(self.root.path()),
                ..self.dirs(None, "/src/cards")
            };
            let authority = MemAuthority::new(self.ledger.clone()).herds_in(self.root.path());
            app.apply(serve_whole(request, herdr, authority, &dirs), now)
                .unwrap();
        }

        fn app(&self, herdr: &FakeHerdr, now: Instant) -> App {
            let mut app = App::new(Options::default(), truecolor());
            self.poll(&mut app, herdr, now);
            app
        }

        fn lock(&self, file: &str) -> std::path::PathBuf {
            self.root.path().join(file)
        }
    }

    fn default_live(status: AgentStatus) -> FakeHerdr {
        FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(Some("shepherd"), "w4:p12", status))
    }

    fn select_shepherd(app: &mut App, name: &str) {
        let key = Key::Shepherd(name.into());
        let index = app.keys_in_order().iter().position(|k| *k == key);
        app.select(index.unwrap_or_else(|| panic!("no row for {name}")));
    }

    fn shepherd_row(app: &App, now: Instant, name: &str) -> String {
        let shown = text(&render_at(app, now, 90, 40));
        let row = shown.iter().find(|l| l.starts_with(&format!("{name} ")));
        row.unwrap_or_else(|| panic!("no row for {name} in {shown:#?}"))
            .clone()
    }

    #[test]
    fn the_shepherds_box_sits_above_the_herds_with_how_long_a_live_one_held_its_status() {
        let (world, t0) = (two_shepherds(), Instant::now());
        let mut app = world.app(&default_live(AgentStatus::Idle), t0);
        world.poll(&mut app, &default_live(AgentStatus::Working), t0 + POLL);
        let now = t0 + POLL + Duration::from_secs(3 * 60);

        let shown = text(&render_at(&app, now, 90, 40));

        let top = shown.iter().position(|l| l.starts_with("╭ shepherds ─"));
        let herd = shown.iter().position(|l| l.starts_with("╭ caelumwise "));
        assert!(top.unwrap() < herd.unwrap(), "{shown:#?}");
        assert_eq!(
            shepherd_row(&app, now, "shepherd"),
            "shepherd         working   for 3m   1 herd  w4:p12"
        );
        assert_eq!(
            shepherd_row(&app, now, "shepherd-caelum"),
            "shepherd-caelum  not live           1 herd"
        );
    }

    #[test]
    fn a_live_shepherd_shows_no_watch_once_its_lock_is_unheld_for_over_60s() {
        let (world, t0) = (two_shepherds(), Instant::now());
        let herdr = default_live(AgentStatus::Working);
        let mut app = world.app(&herdr, t0);
        let shows = |app: &App, now| shepherd_row(app, now, "shepherd").contains("no watch");

        world.poll(&mut app, &herdr, t0 + Duration::from_secs(60));
        assert!(!shows(&app, t0 + Duration::from_secs(65)), "at 60s");

        world.poll(&mut app, &herdr, t0 + Duration::from_secs(61));
        let now = t0 + Duration::from_secs(61);
        assert_eq!(
            shepherd_row(&app, now, "shepherd"),
            "shepherd         working, no watch           1 herd  w4:p12"
        );
        assert!(!shepherd_row(&app, now, "shepherd-caelum").contains("no watch"));
    }

    #[test]
    fn a_watch_re_armed_within_60s_shows_nothing_and_starts_the_count_again() {
        let (world, t0) = (two_shepherds(), Instant::now());
        let herdr = both_shepherds_live();
        let at = |secs| t0 + Duration::from_secs(secs);
        let mut app = world.app(&herdr, t0);
        let hold = |file: &str| {
            let file = crate::lock::open(&world.lock(file)).unwrap();
            crate::lock::Lock::try_take(file).unwrap().unwrap()
        };

        let held = [hold("watch.lock"), hold("watch-shepherd-caelum.lock")];
        world.poll(&mut app, &herdr, at(50));
        world.poll(&mut app, &herdr, at(120));
        drop(held);
        world.poll(&mut app, &herdr, at(130));
        world.poll(&mut app, &herdr, at(190));

        for name in ["shepherd", "shepherd-caelum"] {
            let row = shepherd_row(&app, at(190), name);
            assert!(!row.contains("no watch"), "{row}");
        }
        world.poll(&mut app, &herdr, at(191));
        for name in ["shepherd", "shepherd-caelum"] {
            let row = shepherd_row(&app, at(191), name);
            assert!(row.contains("no watch"), "{row}");
        }
    }

    #[test]
    fn a_shepherd_live_for_under_60s_never_shows_no_watch_however_long_it_was_down() {
        let (world, t0) = (two_shepherds(), Instant::now());
        let at = |secs| t0 + Duration::from_secs(secs);
        let down = FakeHerdr::new(&[("w1", "main")]);
        let live = default_live(AgentStatus::Working);
        let shows = |app: &App, now| shepherd_row(app, now, "shepherd").contains("no watch");
        let mut app = world.app(&down, t0);
        world.poll(&mut app, &down, at(300));

        for secs in [302, 362] {
            world.poll(&mut app, &live, at(secs));
            assert!(!shows(&app, at(secs)), "at {secs}s");
        }
        world.poll(&mut app, &live, at(363));
        assert!(shows(&app, at(363)), "live for 61s");

        world.poll(&mut app, &down, at(365));
        world.poll(&mut app, &live, at(367));
        assert!(!shows(&app, at(367)), "started again");
    }

    #[test]
    fn a_shepherd_started_in_another_pane_between_polls_counts_from_its_own_start() {
        let (world, t0) = (two_shepherds(), Instant::now());
        let at = |secs| t0 + Duration::from_secs(secs);
        let herdr = default_live(AgentStatus::Working);
        let mut app = world.app(&herdr, t0);
        world.poll(&mut app, &herdr, at(61));
        assert!(shepherd_row(&app, at(61), "shepherd").contains("no watch"));

        let replaced = FakeHerdr::new(&[("w1", "main")]).with_raw_agent(agent(
            Some("shepherd"),
            "w4:p13",
            AgentStatus::Working,
        ));
        world.poll(&mut app, &replaced, at(63));

        let row = shepherd_row(&app, at(63), "shepherd");
        assert!(row.contains("w4:p13") && !row.contains("no watch"), "{row}");
    }

    #[test]
    fn a_watch_lock_that_cant_be_read_shows_no_warning() {
        let (world, t0) = (two_shepherds(), Instant::now());
        std::fs::write(world.lock("watch.lock"), "garbled").unwrap();
        std::fs::create_dir(world.lock("watch-shepherd-caelum.lock")).unwrap();
        let herdr = both_shepherds_live();
        let mut app = world.app(&herdr, t0);
        let now = t0 + Duration::from_secs(600);
        world.poll(&mut app, &herdr, now);

        for name in ["shepherd", "shepherd-caelum"] {
            let row = shepherd_row(&app, now, name);
            assert!(!row.contains("no watch"), "{row}");
        }
    }

    #[test]
    fn the_view_opens_on_the_first_member_and_k_reaches_the_shepherds() {
        let (world, now) = (two_shepherds(), Instant::now());
        let mut app = world.app(&both_shepherds_live(), now);
        assert_eq!(app.selected_key, Some(Key::Member("cw-1".into())));

        app.press(KeyCode::Char('k'), now);
        assert_eq!(
            app.selected_key,
            Some(Key::Shepherd("shepherd-caelum".into()))
        );
        let shown = text(&render_at(&app, now, 90, 40)).join("\n");
        assert!(shown.contains("herds caelumwise"), "{shown}");

        world.poll(&mut app, &both_shepherds_live(), now + POLL);
        assert_eq!(
            app.selected_key,
            Some(Key::Shepherd("shepherd-caelum".into()))
        );
    }

    #[test]
    fn enter_on_a_shepherds_row_focuses_a_live_one_and_else_says_to_press_s() {
        let (world, now) = (two_shepherds(), Instant::now());
        let mut app = world.app(&default_live(AgentStatus::Idle), now);

        select_shepherd(&mut app, "shepherd");
        assert_eq!(
            app.press(KeyCode::Enter, now),
            Some(Request::Focus("w4:p12".into()))
        );

        select_shepherd(&mut app, "shepherd-caelum");
        assert_eq!(app.press(KeyCode::Enter, now), None);
        assert_eq!(
            app.message.as_deref(),
            Some("shepherd-caelum isn't live; press s to start it")
        );
    }

    #[test]
    fn enter_on_a_shepherd_that_cant_be_checked_doesnt_call_it_not_live() {
        let (world, now) = (two_shepherds(), Instant::now());
        let mut herdr = default_live(AgentStatus::Idle);
        herdr.unreachable = true;
        let mut app = world.app(&herdr, now);
        assert!(shepherd_row(&app, now, "shepherd").contains("unknown"));

        select_shepherd(&mut app, "shepherd");
        assert_eq!(app.press(KeyCode::Enter, now), None);
        assert_eq!(
            app.message.as_deref(),
            Some("can't tell whether shepherd is live; press s to focus or start it")
        );
    }

    #[test]
    fn s_on_a_shepherds_row_brings_up_that_one_not_the_one_the_cwd_names() {
        let (world, now) = (two_shepherds(), Instant::now());
        let herdr = default_live(AgentStatus::Idle);
        let view = herdr.add_tab("w1", "view", std::path::Path::new("/repo"), true);
        let dirs = world.dirs(Some(&view), "/src/caelum");
        let mut app = world.app(&herdr, now);
        let mut press_s = |name: &str| {
            select_shepherd(&mut app, name);
            let request = app.press(KeyCode::Char('s'), now).unwrap();
            let authority = MemAuthority::new(world.ledger.clone()).herds_in(world.root.path());
            app.apply(serve_whole(request, &herdr, authority, &dirs), now)
                .unwrap();
            app.message.clone().unwrap()
        };

        assert_eq!(press_s("shepherd"), "s: shepherd, live in w4:p12");
        assert_eq!(herdr.focused(), ["w4:p12"]);

        let shown = press_s("shepherd-caelum");
        assert!(
            shown.starts_with("s: shepherd-caelum, started in "),
            "{shown}"
        );
        assert_eq!(herdr.started()[0].name, "shepherd-caelum");
    }

    #[test]
    fn a_shepherd_is_no_stray_and_leaves_the_quiet_herd_quiet() {
        let now = Instant::now();
        let world = TwoShepherds {
            ledger: MemLedger::default(),
            ..two_shepherds()
        };
        let app = world.app(&both_shepherds_live(), now);

        let shown = text(&render_at(&app, now, 90, 40)).join("\n");

        assert!(shown.contains("╭ +0 strays "), "{shown}");
        assert!(shown.contains("the herd is quiet"), "{shown}");
        assert!(shown.contains("nothing waiting on you"), "{shown}");
        assert_eq!(app.panes(), ["w1:p5", "w7:pZ"]);
    }
}
