//! Screen reader support for interactive search, through [OSC 508](https://osc508.github.io).
//!
//! When the terminal supports it, every frame is also published as an accessibility tree. Its focus
//! is the search field, so that a screen reader echoes what's typed there, and the field names the
//! selected result as its active descendant. When the user goes to a result, the focus goes along
//! until they are back at the field, because VoiceOver only leaves a result when the focus does. The
//! terminal forwards a screen reader's actions back
//! here. Focusing a result selects it, and clicking a result accepts it like Enter does.

use std::collections::HashMap;
use std::fmt::Write as _;

use atuin_client::history::{History, HistoryImported};
use atuin_client::settings::{FilterMode, SearchMode, Settings};
use jiff::{SignedDuration, Timestamp};
use osc508::{Action, ActionName, Bounds, Client, Element, Live, Region, Role, Selection, Tree};
use ratatui::crossterm::event::Sequence;
use ratatui::layout::Rect;

use super::super::inspector::Stats as InspectorStats;
use super::super::inspector::browser::{View as InspectorView, spoken_guide};
use super::State;

/// The search field's key.
const SEARCH: &str = "search";
/// The key of the list of results.
const RESULTS: &str = "results";

/// What a screen reader asked for, applied by the interactive loop on its own thread.
#[derive(Debug, PartialEq, Eq)]
pub enum Request {
    /// Select the result at this index.
    Select(usize),
    /// Accept the result at this index, as Enter would.
    Accept(usize),
    /// Replace the search query.
    SetQuery(String),
}

pub struct A11y {
    client: Client,
    /// Where each result in the last published tree is, by its element's key.
    results: HashMap<String, usize>,
    /// Whether search draws below the prompt rather than on the whole screen.
    inline: bool,
}

impl A11y {
    /// Asks the terminal whether it supports OSC 508. The answer comes in through [`A11y::hear`].
    /// Call this after the terminal has been put in raw mode.
    pub fn new(inline: bool) -> Self {
        Self {
            client: Client::start("Atuin history search"),
            results: HashMap::new(),
            inline,
        }
    }

    /// Handles a sequence from the terminal that crossterm has no event of its own for. The
    /// library takes the OSC 508 ones and ignores the rest.
    pub fn hear(&self, sequence: &Sequence) {
        self.client.feed(&sequence.to_bytes());
    }

    /// Takes what screen readers have asked for since the last call.
    pub fn requests(&self) -> Vec<Request> {
        let actions = self.client.drain_actions();
        actions.into_iter().filter_map(|action| request(action, &self.results)).collect()
    }

    /// Publishes what the last frame showed, if anything is reading it.
    pub fn publish(
        &mut self,
        app: &State,
        results: &[History],
        stats: Option<&InspectorStats>,
        inspecting: Option<&History>,
        settings: &Settings,
    ) {
        if !self.client.wanted() {
            return;
        }
        let now = (app.now)();
        let (region, place) = place(self.inline, app);
        let description = format!(
            "filter: {}, mode: {}",
            filter_name(app.search.filter_mode),
            search_mode_name(app.search_mode()),
        );
        let caret = app.search.input.substring().chars().count();
        let mut search = Element {
            role: Role::Combobox,
            label: Some("Search history".to_string()),
            description: Some(description),
            value: Some(app.search.input.as_str().to_string()),
            selection: Some(Selection {
                anchor: caret,
                focus: caret,
            }),
            expanded: Some(app.tab_index == 0),
            actions: vec![ActionName::SetValue],
            bounds: app.drawn.input.and_then(place),
            ..Element::new(SEARCH)
        };
        let count = Element {
            role: Role::Status,
            label: Some(count(results.len())),
            live: Some(Live::Polite),
            ..Element::new("count")
        };

        self.results.clear();
        let (content, focus) = if app.tab_index == 0 {
            let start = app.results_state.offset();
            let end = (start + app.results_state.max_entries()).min(results.len());
            let visible = results.iter().enumerate().take(end).skip(start);
            self.results =
                visible.clone().map(|(index, entry)| (result_key(entry), index)).collect();
            let selected = app.results_state.selected();
            let options = visible.map(|(index, entry)| Element {
                actions: vec![ActionName::Click, ActionName::Focus],
                bounds: app.results_state.row(index).and_then(place),
                ..option(
                    result_key(entry),
                    describe(entry, now),
                    index,
                    results.len(),
                    index == selected,
                )
            });
            let list = Element {
                bounds: place(app.results_state.area()),
                ..list_box(RESULTS, "Results", options.collect())
            };
            search.controls = vec![RESULTS.to_string()];
            let selected = results.get(selected).map(result_key);
            match selected {
                Some(selected) if app.at_result => (list, selected),
                selected => {
                    search.active_descendant = selected;
                    (list, SEARCH.to_string())
                }
            }
        } else {
            inspector(app, results, stats, inspecting, now)
        };

        let tree = Tree {
            root: Element {
                role: Role::Group,
                label: Some("Atuin history search".to_string()),
                children: vec![text("help", help(app, settings)), search, count, content],
                bounds: place(app.drawn.area),
                ..Element::new("atuin")
            },
            focus,
            region,
            ..Tree::default()
        };
        // The terminal keeps the last tree that it could take.
        if let Err(error) = self.client.publish(&tree) {
            tracing::warn!("could not publish the accessibility tree: {error}");
        }
    }
}

/// The region that the last frame was drawn in, and how to turn a rectangle of the screen into
/// bounds in it, which gives `None` where it can't. `inline` is whether search draws below the
/// prompt rather than on the whole screen.
fn place(inline: bool, app: &State) -> (Option<Region>, impl Fn(Rect) -> Option<Bounds> + Copy) {
    let area = app.drawn.area;
    let (region, top) = if inline {
        // Bounds are relative to the region's top row, which the terminal finds from the
        // cursor's. Without a cursor to go by, there are none.
        let cursor = app.drawn.cursor.and_then(|(_, y)| y.checked_sub(area.y));
        let cursor = cursor.filter(|&row| row < area.height);
        let region = Region {
            rows: area.height,
            cursor: cursor.filter(|&row| row + 1 != area.height),
        };
        (Some(region), cursor.map(|_| area.y))
    } else {
        (None, Some(0))
    };
    let place = move |rect: Rect| {
        let top = top?;
        let rect = rect.intersection(area);
        (!rect.is_empty()).then(|| Bounds {
            col: rect.x,
            row: rect.y - top,
            cols: rect.width,
            rows: rect.height,
        })
    };
    (region, place)
}

/// What an action on the last published tree asks for. `results` says where each result in that
/// tree is. `None` for an action on something that's no longer there.
fn request(action: Action, results: &HashMap<String, usize>) -> Option<Request> {
    match action.name {
        ActionName::SetValue if action.key == SEARCH => action.value.map(Request::SetQuery),
        ActionName::Focus => results.get(&action.key).copied().map(Request::Select),
        ActionName::Click => results.get(&action.key).copied().map(Request::Accept),
        _ => None,
    }
}

fn result_key(entry: &History) -> String {
    format!("result {}", entry.id)
}

fn text(key: impl Into<String>, label: impl Into<String>) -> Element {
    Element {
        role: Role::Text,
        label: Some(label.into()),
        ..Element::new(key)
    }
}

fn list_box(key: &str, label: &str, children: Vec<Element>) -> Element {
    Element {
        role: Role::Listbox,
        label: Some(label.to_string()),
        children,
        ..Element::new(key)
    }
}

/// An option at `index` in a list of `size`, which may not all be on screen.
fn option(key: String, label: String, index: usize, size: usize, selected: bool) -> Element {
    Element {
        role: Role::Option,
        label: Some(label),
        selected: Some(selected),
        pos: Some(index + 1),
        size: Some(size),
        ..Element::new(key)
    }
}

/// The inspector, and the key of the element in it that has the focus.
fn inspector(
    app: &State,
    results: &[History],
    stats: Option<&InspectorStats>,
    inspecting: Option<&History>,
    now: Timestamp,
) -> (Element, String) {
    let browser = &app.inspecting_state.browser;
    let view = match browser.view {
        InspectorView::Runs => "runs",
        InspectorView::Session => "session",
        InspectorView::Stats => "stats",
        InspectorView::Output => "output",
    };
    let mut focus = "inspector".to_string();
    let mut children = Vec::new();
    if let Some(entry) = inspecting.or_else(|| results.get(app.results_state.selected())) {
        let (position, lines) = browser.list_position();
        children.push(text("command", describe(entry, now)));
        match browser.view {
            InspectorView::Stats => {
                let metrics = stats.into_iter().flat_map(InspectorStats::metrics).enumerate();
                children.extend(metrics.map(|(index, (label, value))| {
                    text(format!("metric {index}"), format!("{label}: {value}"))
                }));
            }
            InspectorView::Runs | InspectorView::Session => {
                let label = if browser.view == InspectorView::Runs {
                    "Runs of this command"
                } else {
                    "Commands in this session"
                };
                let runs: Vec<_> = browser.spoken_runs(home_relative).collect();
                let size = runs.len();
                let run_key = |index| format!("run {index}");
                if position < size {
                    focus = run_key(position);
                }
                let options = runs.into_iter().enumerate().map(|(index, run)| {
                    option(run_key(index), run, index, size, index == position)
                });
                children.push(list_box("runs", label, options.collect()));
            }
            InspectorView::Output => {
                children.push(text("output", format!("Output, line {} of {lines}", position + 1)));
            }
        }
    } else {
        children.push(text("empty", "Nothing to inspect"));
    }
    let inspector = Element {
        role: Role::Group,
        label: Some(format!("Inspector, {view}")),
        children,
        ..Element::new("inspector")
    };
    (inspector, focus)
}

fn help(app: &State, settings: &Settings) -> String {
    if app.tab_index == 0 {
        let enter = if settings.enter_accept {
            "run"
        } else {
            "edit"
        };
        format!("Escape: exit, Tab: edit, Enter: {enter}, Control O: inspect")
    } else {
        spoken_guide(app.inspecting_state.browser.view, &app.inspecting_state.bindings)
    }
}

fn count(len: usize) -> String {
    match len {
        0 => "No results".to_string(),
        1 => "1 result".to_string(),
        n => format!("{n} results"),
    }
}

/// A result as one sentence, e.g. "cargo build, 2 minutes ago, took 3 seconds, in ~/box, exit 0".
///
/// What isn't known is left out, because hearing "unknown" on every row is slow. Imported history
/// has no directory or exit code, and often a duration of 0.
fn describe(entry: &History, now: Timestamp) -> String {
    let mut text = entry.command.trim().to_string();
    let _ = write!(text, ", {}", ago(now.duration_since(entry.timestamp)));
    if entry.duration > 0 {
        let _ = write!(text, ", took {}", amount(SignedDuration::from_nanos(entry.duration)));
    }
    if !entry.cwd.is_empty() && entry.cwd != HistoryImported::UNKNOWN_CWD {
        let _ = write!(text, ", in {}", home_relative(&entry.cwd));
    }
    match entry.exit {
        0 => text.push_str(", exit 0"),
        n if n < 0 => {}
        n => {
            let _ = write!(text, ", failed, exit {n}");
        }
    }
    text
}

fn ago(elapsed: SignedDuration) -> String {
    if elapsed.as_secs() < 1 {
        "just now".to_string()
    } else if elapsed.as_secs() < 60 {
        // Counting the seconds would change what the focused result says every second.
        "less than a minute ago".to_string()
    } else {
        format!("{} ago", amount(elapsed))
    }
}

/// The largest whole unit of a duration, spelled out.
fn amount(duration: SignedDuration) -> String {
    let secs = duration.as_secs().max(0);
    let (n, unit) = match secs {
        0 => (duration.subsec_millis().max(0).into(), "millisecond"),
        1..60 => (secs, "second"),
        60..3_600 => (secs / 60, "minute"),
        3_600..86_400 => (secs / 3_600, "hour"),
        86_400..2_592_000 => (secs / 86_400, "day"),
        2_592_000..31_536_000 => (secs / 2_592_000, "month"),
        _ => (secs / 31_536_000, "year"),
    };
    if n == 1 {
        format!("1 {unit}")
    } else {
        format!("{n} {unit}s")
    }
}

fn home_relative(path: &str) -> String {
    match atuin_common::env::var("HOME") {
        Ok(home) if !home.is_empty() && path.starts_with(&home) => {
            format!("~{}", &path[home.len()..])
        }
        _ => path.to_string(),
    }
}

fn filter_name(mode: FilterMode) -> &'static str {
    match mode {
        FilterMode::Global => "global",
        FilterMode::Host => "this host",
        FilterMode::Session => "this session",
        FilterMode::Directory => "this directory",
        FilterMode::Workspace => "this workspace",
        FilterMode::SessionPreload => "this session and earlier",
    }
}

fn search_mode_name(mode: SearchMode) -> &'static str {
    match mode {
        SearchMode::Prefix => "prefix",
        SearchMode::FullText => "full text",
        SearchMode::Fuzzy => "fuzzy",
        SearchMode::DaemonFuzzy => "daemon fuzzy",
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("result a", ActionName::Click, None, Some(Request::Accept(3)))]
    #[case("result a", ActionName::Focus, None, Some(Request::Select(3)))]
    #[case("result gone", ActionName::Click, None, None)]
    #[case(SEARCH, ActionName::SetValue, Some("git"), Some(Request::SetQuery("git".to_string())))]
    #[case(SEARCH, ActionName::SetValue, None, None)]
    fn actions_become_requests(
        #[case] key: &str,
        #[case] name: ActionName,
        #[case] value: Option<&str>,
        #[case] expected: Option<Request>,
    ) {
        let results = HashMap::from([("result a".to_string(), 3)]);
        let mut action = Action::new(key, name);
        action.value = value.map(ToString::to_string);
        assert_eq!(request(action, &results), expected);
    }

    #[rstest]
    #[case(SignedDuration::from_secs(1), "less than a minute ago")]
    #[case(SignedDuration::from_secs(59), "less than a minute ago")]
    #[case(SignedDuration::from_secs(60), "1 minute ago")]
    fn recent_ages_do_not_count_seconds(#[case] elapsed: SignedDuration, #[case] spoken: &str) {
        assert_eq!(ago(elapsed), spoken);
    }

    #[rstest]
    #[case::imported(-1, 0, "unknown", "")]
    #[case::never_timed(-1, -1, "unknown", "")]
    #[case::recorded(0, 2_000_000_000, "/srv", ", took 2 seconds, in /srv, exit 0")]
    #[case::failed(2, 2_000_000_000, "/srv", ", took 2 seconds, in /srv, failed, exit 2")]
    fn only_known_details_are_spoken(
        #[case] exit: i64,
        #[case] duration: i64,
        #[case] cwd: &str,
        #[case] details: &str,
    ) {
        let entry: History = HistoryImported::builder()
            .timestamp(Timestamp::from_second(1_800_000_000).unwrap())
            .command("ls")
            .cwd(cwd)
            .exit(exit)
            .duration(duration)
            .build()
            .into();
        let now = Timestamp::from_second(1_800_000_030).unwrap();
        assert_eq!(describe(&entry, now), format!("ls, less than a minute ago{details}"));
    }

    #[rstest]
    #[case(SignedDuration::from_millis(120), "120 milliseconds")]
    #[case(SignedDuration::from_secs(1), "1 second")]
    #[case(SignedDuration::from_secs(150), "2 minutes")]
    #[case(SignedDuration::from_hours(49), "2 days")]
    fn amounts_are_spoken(#[case] duration: SignedDuration, #[case] spoken: &str) {
        assert_eq!(amount(duration), spoken);
    }
}
