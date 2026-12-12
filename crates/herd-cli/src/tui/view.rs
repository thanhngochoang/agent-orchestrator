//! Rendering of `App`. Agent text is sanitised again here so no control
//! character can reach the terminal even if a caller forgot to.

use ratatui::Frame;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState};

use super::app::{App, Detail, Input, Pane};
use crate::inbox::sanitise;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

const HELP: &str = "Tab pane  j/k move  l log  d diff  Enter open  PgUp/PgDn scroll  y approve  n deny  a answer  A answer all  r refresh  Esc close  q quit";

/// Splits `s` into pieces at most `width` columns wide (by character, so a
/// long JSON string or command is shown whole).
fn wrap_into(s: &str, width: usize, out: &mut Vec<String>) {
    let mut cur = String::new();
    let mut w = 0;
    for (i, c) in s.char_indices() {
        let cw = if c.is_ascii() {
            1
        } else {
            Span::raw(&s[i..i + c.len_utf8()]).width()
        };
        if w + cw > width && !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
            w = 0;
        }
        cur.push(c);
        w += cw;
    }
    out.push(cur);
}

/// Rows `s` takes in the detail pane at `width` (one when unwrapped).
pub(super) fn wrapped_rows(s: &str, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let mut v = Vec::new();
    wrap_into(&sanitise(s), width, &mut v);
    v.len()
}

/// The detail pane: sanitised, wrapped for a log or request (a diff keeps
/// its columns), scrolled to `app.detail_scroll` (`None` = bottom). Records
/// the page size for the page keys.
fn render_detail(frame: &mut Frame, app: &App, area: Rect) {
    let title = match &app.detail {
        Detail::Log(r) => format!("Log {r}"),
        Detail::Diff(r) => format!("Diff {r}"),
        Detail::Request(id) => format!("Request #{id}"),
        Detail::None => String::new(),
    };
    let width = usize::from(area.width.saturating_sub(2));
    let height = usize::from(area.height.saturating_sub(2));
    app.detail_width.set(width);
    let wrap = matches!(app.detail, Detail::Log(_) | Detail::Request(_)) && width > 0;
    let mut lines = Vec::new();
    for l in &app.detail_lines {
        let l = sanitise(l);
        if wrap {
            wrap_into(&l, width, &mut lines);
        } else {
            lines.push(l);
        }
    }
    let max_top = lines.len().saturating_sub(height);
    app.detail_view.set((max_top, height));
    let top = match app.detail {
        Detail::Log(_) => max_top - app.detail_scroll.unwrap_or(0).min(max_top),
        _ => app.detail_scroll.unwrap_or(max_top).min(max_top),
    };
    let shown: Vec<Line> = lines
        .into_iter()
        .skip(top)
        .take(height)
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(shown).block(block(&title, false)), area);
}

fn block(title: &str, focused: bool) -> Block<'static> {
    let b = Block::default()
        .borders(Borders::ALL)
        .title(sanitise(title));
    if focused {
        b.border_style(Style::default().add_modifier(Modifier::BOLD))
    } else {
        b
    }
}

fn table(
    frame: &mut Frame,
    area: Rect,
    title: &str,
    header: &[&str],
    rows: Vec<Vec<String>>,
    widths: Vec<Constraint>,
    (focused, selected): (bool, usize),
) {
    let header = Row::new(header.iter().map(|h| Cell::from(h.to_string())))
        .style(Style::default().add_modifier(Modifier::UNDERLINED));
    let empty = rows.is_empty();
    let rows: Vec<Row> = rows
        .into_iter()
        .map(|r| {
            Row::new(
                r.iter()
                    .map(|c| Cell::from(sanitise(c)))
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let t = Table::new(rows, widths)
        .header(header)
        .block(block(title, focused))
        .row_highlight_style(Style::default().add_modifier(Modifier::REVERSED));
    let mut state = TableState::default();
    if !empty {
        state.select(Some(selected));
    }
    frame.render_stateful_widget(t, area, &mut state);
}

pub fn render(frame: &mut Frame, app: &App) {
    let [top, body, bottom] = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(0),
        Constraint::Length(1),
    ])
    .areas(frame.area());

    let plan = match app.snapshot.view.plans.last() {
        Some([id, state, goal]) => format!("{id} {state} {goal}"),
        None => "no plan".to_string(),
    };
    frame.render_widget(Paragraph::new(sanitise(&plan)), top);

    let (tables, detail) = if app.detail == Detail::None {
        (body, None)
    } else {
        let [a, b] =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(body);
        (a, Some(b))
    };
    let [tasks_a, runs_a, reqs_a] = Layout::vertical([
        Constraint::Percentage(34),
        Constraint::Percentage(33),
        Constraint::Percentage(33),
    ])
    .areas(tables);

    let v = &app.snapshot.view;
    table(
        frame,
        tasks_a,
        "Tasks",
        &["TASK", "STATE", "TITLE", "NOTE"],
        v.tasks
            .iter()
            .map(|t| {
                vec![
                    t.id.to_string(),
                    t.state.clone(),
                    t.title.clone(),
                    t.note.clone(),
                ]
            })
            .collect(),
        vec![
            Constraint::Length(10),
            Constraint::Length(10),
            Constraint::Percentage(50),
            Constraint::Percentage(50),
        ],
        (app.pane == Pane::Tasks, app.task_index()),
    );
    table(
        frame,
        runs_a,
        "Runs",
        &["RUN", "PROFILE", "STATE", "ELAPSED", "NOTE"],
        app.visible_runs()
            .iter()
            .map(|r| {
                vec![
                    r.id.to_string(),
                    r.profile.clone(),
                    r.state.clone(),
                    r.elapsed.clone(),
                    r.note.clone(),
                ]
            })
            .collect(),
        vec![
            Constraint::Length(22),
            Constraint::Length(12),
            Constraint::Length(12),
            Constraint::Length(8),
            Constraint::Fill(1),
        ],
        (app.pane == Pane::Runs, app.run_index()),
    );
    table(
        frame,
        reqs_a,
        "Requests",
        &["REQUEST"],
        v_requests(app),
        vec![Constraint::Fill(1)],
        (app.pane == Pane::Requests, app.request_index()),
    );

    if let Some(area) = detail {
        render_detail(frame, app, area);
    }

    let (bar, acts_on) = match &app.input {
        Input::ConfirmApprove(id) => (
            format!("approve #{id}? [Enter = approve, any other key = cancel]"),
            Some(*id),
        ),
        Input::Deny { id, reason } => (
            format!("deny #{id}? reason (Enter = none): {reason}"),
            Some(*id),
        ),
        Input::Answer { id, text, all } => {
            let scope = if *all { " (all)" } else { "" };
            (format!("answer #{id}{scope}: {text}"), Some(*id))
        }
        Input::None if !app.status.is_empty() => (app.status.clone(), None),
        Input::None => (HELP.to_string(), None),
    };
    let mut bar = sanitise(&bar);
    if let Some(id) = acts_on {
        // Show what is being decided, truncated to the width that is left.
        let target = match app.snapshot.requests.iter().find(|r| r.id == id) {
            Some(r) => sanitise(&r.line),
            None => "(no longer pending)".to_string(),
        };
        bar = fit_bar(&bar, &target, usize::from(bottom.width));
    }
    frame.render_widget(Paragraph::new(bar), bottom);
}

/// `bar` followed by as much of `target` as fits in `width` display cells.
fn fit_bar(bar: &str, target: &str, width: usize) -> String {
    let mut room = width.saturating_sub(bar.width() + 3);
    let mut out = bar.to_string();
    if room > 0 {
        out.push_str("  ");
        for c in target.chars() {
            let cw = c.width().unwrap_or(0);
            if cw > room {
                break;
            }
            room -= cw;
            out.push(c);
        }
    }
    out
}

fn v_requests(app: &App) -> Vec<Vec<String>> {
    app.snapshot
        .requests
        .iter()
        .map(|r| vec![r.line.clone()])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::{RunRow, StatusView, TaskRow};
    use crate::tui::snapshot::{RequestLine, Snapshot};
    use herd_core::ids::{RunId, TaskId};
    use herd_core::request::RequestKind;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn app_with_title(title: &str) -> App {
        App::new(Snapshot {
            view: StatusView {
                plans: vec![["plan-1".into(), "approved".into(), "goal".into()]],
                tasks: vec![TaskRow {
                    id: TaskId::from_seq(3),
                    state: "running".into(),
                    title: title.into(),
                    note: String::new(),
                }],
                runs: vec![RunRow {
                    id: RunId::parse("task-3-claude").unwrap(),
                    task: TaskId::from_seq(3),
                    profile: "claude".into(),
                    state: "running".into(),
                    elapsed: "1m".into(),
                    note: String::new(),
                }],
            },
            requests: vec![RequestLine {
                id: 7,
                run: RunId::parse("task-3-claude").unwrap(),
                kind: RequestKind::Command,
                line: "#7 COMMAND cargo test".into(),
            }],
        })
    }

    fn draw(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, app)).unwrap();
        term.backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect()
    }

    #[test]
    fn render_shows_tables() {
        let s = draw(&app_with_title("hello"), 120, 40);
        for want in ["TASK", "RUN", "task-3", "#7", "hello"] {
            assert!(s.contains(want), "missing {want}");
        }
    }

    #[test]
    fn render_confirm_bar() {
        let mut a = app_with_title("hello");
        a.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(
            draw(&a, 120, 40).contains("approve #7? [Enter = approve, any other key = cancel]")
        );
    }

    #[test]
    fn render_confirm_bar_shows_request() {
        let mut a = app_with_title("hello");
        a.on_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert!(draw(&a, 120, 40).contains(
            "approve #7? [Enter = approve, any other key = cancel]  #7 COMMAND cargo test"
        ));
        a.set_snapshot(Snapshot {
            view: StatusView {
                plans: vec![],
                tasks: vec![],
                runs: vec![],
            },
            requests: vec![],
        });
        assert!(draw(&a, 120, 40).contains(
            "approve #7? [Enter = approve, any other key = cancel]  (no longer pending)"
        ));
        // truncated, never panics on a narrow bar
        draw(&a, 24, 5);
    }

    #[test]
    fn render_sanitises_agent_text() {
        let s = draw(&app_with_title("evil\x1b[2J"), 120, 40);
        assert!(!s.contains('\x1b'));
        assert!(s.contains('\u{FFFD}'));
    }

    /// The text inside the detail pane (the bottom half), whitespace removed.
    fn detail_text(app: &App, w: u16, h: u16) -> String {
        let mut term = Terminal::new(TestBackend::new(w, h)).unwrap();
        term.draw(|f| render(f, app)).unwrap();
        let buf = term.backend().buffer();
        let mut s = String::new();
        // Rows of the bottom half, inside the border.
        for y in (h / 2 + 1)..(h - 2) {
            for x in 1..(w - 1) {
                s.push_str(buf[(x, y)].symbol());
            }
        }
        s.split_whitespace().collect()
    }

    #[test]
    fn long_request_wraps_whole() {
        let mut a = app_with_title("hello");
        let cmd: String = (0..300)
            .map(|i| char::from(b'a' + (i % 26) as u8))
            .collect();
        a.open_detail(
            Detail::Request(7),
            vec!["{".into(), format!("  \"command\": \"{cmd}\""), "}".into()],
        );
        let s = detail_text(&a, 100, 40);
        assert!(s.contains(&cmd), "{s}");
    }

    #[test]
    fn log_opens_at_bottom_and_scrolls() {
        let mut a = app_with_title("hello");
        let lines: Vec<String> = (1..=200).map(|i| format!("L{i:03}")).collect();
        a.open_detail(Detail::Log(RunId::parse("task-3-claude").unwrap()), lines);
        let s = draw(&a, 100, 40);
        assert!(s.contains("L200"), "last line shown at open");
        assert!(!s.contains("L001"));
        a.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
        let s = draw(&a, 100, 40);
        assert!(!s.contains("L200"), "PgUp moved up");
        assert!(s.contains("L180"), "{s}");
        a.on_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        assert!(draw(&a, 100, 40).contains("L001"));
        a.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        a.detail_lines.push("L202".into());
        assert!(draw(&a, 100, 40).contains("L202"), "End follows again");
    }

    #[test]
    fn scrolled_log_does_not_drift() {
        let mut a = app_with_title("hello");
        let lines: Vec<String> = (1..=200).map(|i| format!("L{i:03}")).collect();
        a.open_detail(Detail::Log(RunId::parse("task-3-claude").unwrap()), lines);
        draw(&a, 100, 40); // records the page size
        for _ in 0..5 {
            a.on_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE));
            draw(&a, 100, 40);
        }
        let before = detail_text(&a, 100, 40);
        // The tail window slides: three lines leave at the top, three arrive.
        let mut newer = a.detail_lines.clone();
        newer.drain(..3);
        newer.extend((201..=203).map(|i| format!("L{i}")));
        a.update_log_lines(newer);
        assert_eq!(detail_text(&a, 100, 40), before, "new lines moved the view");
        a.on_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        assert!(draw(&a, 100, 40).contains("L203"));
    }

    #[test]
    fn bar_width_counts_display_width() {
        use unicode_width::UnicodeWidthStr;
        let out = super::fit_bar("approve #7?", &"世界".repeat(40), 30);
        assert!(out.width() <= 30, "{out} is {} cells", out.width());
        assert!(out.contains('世'), "{out}");
        // A bar already wider than the room gets no target.
        assert_eq!(super::fit_bar("approve #7?", "世界", 5), "approve #7?");
    }

    #[test]
    fn render_small_terminal_does_not_panic() {
        let mut a = app_with_title("hello");
        a.detail = Detail::Log(RunId::parse("task-3-claude").unwrap());
        a.detail_lines = vec!["x".into()];
        draw(&a, 20, 5);
        draw(&a, 1, 1);
        draw(&a, 0, 0);
    }
}
