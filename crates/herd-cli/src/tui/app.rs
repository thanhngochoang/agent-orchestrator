//! Pure TUI state machine: keys in, `Action`s out. No I/O.

use std::cell::Cell;

use herd_core::ids::RunId;
use herd_core::request::RequestKind;
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

use super::snapshot::{RequestLine, Snapshot};
use crate::inbox::Verdict;
use crate::task::{RunRow, TaskRow};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pane {
    Tasks,
    Runs,
    Requests,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Detail {
    None,
    Log(RunId),
    Diff(RunId),
    Request(i64),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    None,
    ConfirmApprove(i64),
    Deny { id: i64, reason: String },
    Answer { id: i64, text: String, all: bool },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    Refresh,
    Decide { id: i64, verdict: Verdict },
    AnswerAll { id: i64, text: String },
    OpenLog(RunId),
    OpenDiff(RunId),
    OpenRequest(i64),
}

pub struct App {
    pub snapshot: Snapshot,
    pub pane: Pane,
    pub detail: Detail,
    pub detail_lines: Vec<String>,
    /// Scroll position of the detail pane. For a log: wrapped lines above the
    /// bottom (`None`/`Some(0)` = the bottom, which follows new lines), so a
    /// sliding tail window does not move what is shown. Otherwise: the first
    /// visible (wrapped) line, `None` = the bottom.
    pub detail_scroll: Option<usize>,
    /// `(last top line, page height)` of the detail pane, written by the
    /// renderer so page keys know how far they can go.
    pub detail_view: Cell<(usize, usize)>,
    /// Text width of the detail pane, written by the renderer (to count the
    /// wrapped rows of lines that arrive while scrolled up).
    pub detail_width: Cell<usize>,
    pub input: Input,
    pub status: String,
    task_sel: usize,
    run_sel: usize,
    req_sel: usize,
}

/// Index of `id` in `ids`, else the old index clamped to the new length.
fn reselect<T: PartialEq>(ids: &[T], old: Option<&T>, old_idx: usize) -> usize {
    if let Some(i) = old.and_then(|o| ids.iter().position(|x| x == o)) {
        return i;
    }
    old_idx.min(ids.len().saturating_sub(1))
}

impl App {
    pub fn new(snapshot: Snapshot) -> App {
        App {
            snapshot,
            pane: Pane::Tasks,
            detail: Detail::None,
            detail_lines: Vec::new(),
            detail_scroll: None,
            detail_view: Cell::new((0, 0)),
            detail_width: Cell::new(0),
            input: Input::None,
            status: String::new(),
            task_sel: 0,
            run_sel: 0,
            req_sel: 0,
        }
    }

    /// Replaces the snapshot, keeping each selection on the same id.
    pub fn set_snapshot(&mut self, s: Snapshot) {
        let old_task = self.selected_task().map(|t| t.id.clone());
        let old_run = self.selected_run().map(|r| r.id.clone());
        let old_req = self.selected_request().map(|r| r.id);
        self.snapshot = s;
        let tasks: Vec<_> = self
            .snapshot
            .view
            .tasks
            .iter()
            .map(|t| t.id.clone())
            .collect();
        self.task_sel = reselect(&tasks, old_task.as_ref(), self.task_sel);
        let runs: Vec<_> = self.visible_runs().iter().map(|r| r.id.clone()).collect();
        self.run_sel = reselect(&runs, old_run.as_ref(), self.run_sel);
        let reqs: Vec<_> = self.snapshot.requests.iter().map(|r| r.id).collect();
        self.req_sel = reselect(&reqs, old_req.as_ref(), self.req_sel);
    }

    pub fn selected_task(&self) -> Option<&TaskRow> {
        self.snapshot.view.tasks.get(self.task_sel)
    }

    /// Runs of the selected task; all runs when there is no task.
    pub fn visible_runs(&self) -> Vec<&RunRow> {
        let runs = &self.snapshot.view.runs;
        match self.selected_task() {
            Some(t) => runs.iter().filter(|r| r.task == t.id).collect(),
            None => runs.iter().collect(),
        }
    }

    pub fn selected_run(&self) -> Option<&RunRow> {
        self.visible_runs().get(self.run_sel).copied()
    }

    pub fn selected_request(&self) -> Option<&RequestLine> {
        self.snapshot.requests.get(self.req_sel)
    }

    pub fn task_index(&self) -> usize {
        self.task_sel
    }
    pub fn run_index(&self) -> usize {
        self.run_sel
    }
    pub fn request_index(&self) -> usize {
        self.req_sel
    }

    fn move_sel(&mut self, delta: isize) {
        let (len, sel) = match self.pane {
            Pane::Tasks => (self.snapshot.view.tasks.len(), &mut self.task_sel),
            Pane::Runs => {
                let n = self.visible_runs().len();
                (n, &mut self.run_sel)
            }
            Pane::Requests => (self.snapshot.requests.len(), &mut self.req_sel),
        };
        *sel = sel.saturating_add_signed(delta).min(len.saturating_sub(1));
        if self.pane == Pane::Tasks {
            self.run_sel = 0;
        }
    }

    fn cycle(&mut self, back: bool) {
        self.pane = match (self.pane, back) {
            (Pane::Tasks, false) | (Pane::Requests, true) => Pane::Runs,
            (Pane::Runs, false) | (Pane::Tasks, true) => Pane::Requests,
            (Pane::Requests, false) | (Pane::Runs, true) => Pane::Tasks,
        };
    }

    /// Opens the detail pane: a log at its bottom, anything else at the top.
    pub fn open_detail(&mut self, detail: Detail, lines: Vec<String>) {
        self.detail_scroll = match detail {
            Detail::Log(_) => None,
            _ => Some(0),
        };
        self.detail = detail;
        self.detail_lines = lines;
    }

    /// Replaces the lines of the open log with a newer tail. While scrolled
    /// up the position follows the content: the rows that arrived at the
    /// bottom are added to the distance from the bottom, so what is shown
    /// stays put even when the tail window slides.
    pub fn update_log_lines(&mut self, new: Vec<String>) {
        if let Some(up) = self.detail_scroll.filter(|u| *u > 0) {
            let old = &self.detail_lines;
            // Smallest k with old[k..] == new[..old.len() - k]: k lines left
            // at the top, so the last new.len() - (old.len() - k) are fresh.
            let k = (0..=old.len())
                .find(|&k| {
                    let keep = old.len() - k;
                    keep <= new.len() && old[k..] == new[..keep]
                })
                .unwrap_or(old.len());
            let fresh = &new[(old.len() - k).min(new.len())..];
            let width = self.detail_width.get();
            let rows: usize = fresh
                .iter()
                .map(|l| super::view::wrapped_rows(l, width))
                .sum();
            self.detail_scroll = Some(up + rows);
        }
        self.detail_lines = new;
    }

    fn scroll_detail(&mut self, code: KeyCode) {
        let (max_top, page) = self.detail_view.get();
        let page = page.max(1);
        if matches!(self.detail, Detail::Log(_)) {
            let up = self.detail_scroll.unwrap_or(0).min(max_top);
            self.detail_scroll = match code {
                KeyCode::PageUp => Some((up + page).min(max_top)),
                KeyCode::PageDown if up > page => Some(up - page),
                KeyCode::Home => Some(max_top),
                _ => None,
            };
            return;
        }
        let top = self.detail_scroll.unwrap_or(max_top).min(max_top);
        self.detail_scroll = match code {
            KeyCode::PageUp => Some(top.saturating_sub(page)),
            KeyCode::PageDown if top + page < max_top => Some(top + page),
            KeyCode::Home => Some(0),
            _ => None,
        };
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        // A status message stays until the next key; the action this key
        // starts may set a new one.
        self.status.clear();
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        match self.input.clone() {
            Input::None => self.normal_key(key),
            // Only Enter approves: any other key, including the repeats of a
            // held `y`, cancels.
            Input::ConfirmApprove(id) => {
                self.input = Input::None;
                if key.code == KeyCode::Enter {
                    Action::Decide {
                        id,
                        verdict: Verdict::Approve,
                    }
                } else {
                    Action::None
                }
            }
            Input::Deny { .. } | Input::Answer { .. } => self.text_key(key),
        }
    }

    /// Bracketed paste: appended to an open deny/answer line with every line
    /// break turned into one space; ignored otherwise (never confirms).
    pub fn on_paste(&mut self, text: &str) -> Action {
        let buf = match &mut self.input {
            Input::Deny { reason, .. } => reason,
            Input::Answer { text, .. } => text,
            _ => return Action::None,
        };
        let joined = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
        buf.push_str(&joined);
        Action::None
    }

    fn text_key(&mut self, key: KeyEvent) -> Action {
        let buf = match &mut self.input {
            Input::Deny { reason, .. } => reason,
            Input::Answer { text, .. } => text,
            _ => return Action::None,
        };
        match key.code {
            KeyCode::Esc => self.input = Input::None,
            KeyCode::Backspace => {
                buf.pop();
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => buf.push(c),
            KeyCode::Enter => {
                let input = std::mem::replace(&mut self.input, Input::None);
                match input {
                    Input::Deny { id, reason } => {
                        let reason = (!reason.is_empty()).then_some(reason);
                        return Action::Decide {
                            id,
                            verdict: Verdict::Deny(reason),
                        };
                    }
                    Input::Answer { id, text, all } => {
                        if text.trim().is_empty() {
                            self.status = "answer is empty".into();
                            self.input = Input::Answer { id, text, all };
                            return Action::None;
                        }
                        return if all {
                            Action::AnswerAll { id, text }
                        } else {
                            Action::Decide {
                                id,
                                verdict: Verdict::Answer(text),
                            }
                        };
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        Action::None
    }

    fn normal_key(&mut self, key: KeyEvent) -> Action {
        match key.code {
            KeyCode::Tab => self.cycle(false),
            KeyCode::BackTab => self.cycle(true),
            KeyCode::Up | KeyCode::Char('k') => self.move_sel(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_sel(1),
            KeyCode::Char('q') => return Action::Quit,
            KeyCode::Char('r') => return Action::Refresh,
            KeyCode::Esc => {
                self.detail = Detail::None;
                self.detail_lines.clear();
            }
            KeyCode::PageUp | KeyCode::PageDown | KeyCode::Home | KeyCode::End
                if self.detail != Detail::None =>
            {
                self.scroll_detail(key.code)
            }
            KeyCode::Char('l') | KeyCode::Char('d') => {
                let Some(run) = self.selected_run().map(|r| r.id.clone()) else {
                    self.status = "no run selected".into();
                    return Action::None;
                };
                return if key.code == KeyCode::Char('l') {
                    Action::OpenLog(run)
                } else {
                    Action::OpenDiff(run)
                };
            }
            KeyCode::Enter if self.pane == Pane::Requests => {
                if let Some(r) = self.selected_request() {
                    return Action::OpenRequest(r.id);
                }
            }
            KeyCode::Char(c @ ('y' | 'n' | 'a' | 'A')) => self.decision_key(c),
            _ => {}
        }
        Action::None
    }

    /// Starts a two-step decision on the selected request.
    fn decision_key(&mut self, c: char) {
        let Some((id, kind)) = self.selected_request().map(|r| (r.id, r.kind)) else {
            self.status = "no request selected".into();
            return;
        };
        let question = kind == RequestKind::Question;
        match (c, question) {
            ('y', false) => self.input = Input::ConfirmApprove(id),
            ('n', false) => {
                self.input = Input::Deny {
                    id,
                    reason: String::new(),
                }
            }
            ('a' | 'A', true) => {
                self.input = Input::Answer {
                    id,
                    text: String::new(),
                    all: c == 'A',
                }
            }
            (_, true) => {
                self.status = format!("request #{id} is a question; press a to answer");
            }
            (_, false) => {
                self.status = format!("request #{id} is a {}; press y or n", kind.as_str());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::task::StatusView;
    use herd_core::ids::TaskId;

    fn req(id: i64, kind: RequestKind) -> RequestLine {
        RequestLine {
            id,
            run: RunId::parse("task-1-claude").unwrap(),
            kind,
            line: format!("#{id} line"),
        }
    }

    fn snap(reqs: Vec<RequestLine>) -> Snapshot {
        Snapshot {
            view: StatusView {
                plans: vec![],
                tasks: vec![TaskRow {
                    id: TaskId::from_seq(1),
                    state: "running".into(),
                    title: "t".into(),
                    note: String::new(),
                }],
                runs: vec![],
            },
            requests: reqs,
        }
    }

    fn key(c: KeyCode) -> KeyEvent {
        KeyEvent::new(c, KeyModifiers::NONE)
    }
    fn ch(c: char) -> KeyEvent {
        key(KeyCode::Char(c))
    }
    fn app(reqs: Vec<RequestLine>) -> App {
        App::new(snap(reqs))
    }
    fn type_str(a: &mut App, s: &str) {
        for c in s.chars() {
            a.on_key(ch(c));
        }
    }

    #[test]
    fn tab_cycles_panes() {
        let mut a = app(vec![]);
        assert_eq!(a.pane, Pane::Tasks);
        a.on_key(key(KeyCode::Tab));
        assert_eq!(a.pane, Pane::Runs);
        a.on_key(key(KeyCode::Tab));
        assert_eq!(a.pane, Pane::Requests);
        a.on_key(key(KeyCode::Tab));
        assert_eq!(a.pane, Pane::Tasks);
        a.on_key(key(KeyCode::BackTab));
        assert_eq!(a.pane, Pane::Requests);
    }

    #[test]
    fn approve_needs_enter() {
        let mut a = app(vec![req(7, RequestKind::Command)]);
        assert_eq!(a.on_key(ch('y')), Action::None);
        assert_eq!(a.input, Input::ConfirmApprove(7));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Action::Decide {
                id: 7,
                verdict: Verdict::Approve
            }
        );
        assert_eq!(a.input, Input::None);
        a.on_key(ch('y'));
        assert_eq!(a.on_key(ch('x')), Action::None);
        assert_eq!(a.input, Input::None);
    }

    #[test]
    fn second_y_cancels() {
        let mut a = app(vec![req(7, RequestKind::Command)]);
        a.on_key(ch('y'));
        assert_eq!(a.on_key(ch('y')), Action::None);
        assert_eq!(a.input, Input::None, "a held y cancels the bar");
    }

    #[test]
    fn held_y_then_enter_does_not_approve() {
        let mut a = app(vec![req(7, RequestKind::Command)]);
        a.on_key(ch('y'));
        a.on_key(ch('y'));
        let act = a.on_key(key(KeyCode::Enter));
        assert!(!matches!(act, Action::Decide { .. }), "{act:?}");
        assert_eq!(a.input, Input::None);
        // On the Requests pane Enter opens the request, as usual.
        a.pane = Pane::Requests;
        a.on_key(ch('y'));
        a.on_key(ch('y'));
        assert_eq!(a.on_key(key(KeyCode::Enter)), Action::OpenRequest(7));
    }

    #[test]
    fn paste_does_not_confirm() {
        let mut a = app(vec![req(7, RequestKind::Command)]);
        a.on_key(ch('y'));
        assert_eq!(a.on_paste("\n"), Action::None);
        assert_ne!(a.input, Input::None);
        assert_eq!(a.on_key(ch('n')), Action::None);
    }

    #[test]
    fn paste_into_answer_joins_lines() {
        let mut a = app(vec![req(3, RequestKind::Question)]);
        assert_eq!(a.on_paste("ignored"), Action::None);
        assert_eq!(a.input, Input::None);
        a.on_key(ch('a'));
        assert_eq!(a.on_paste("a\nq\ny"), Action::None);
        assert_eq!(
            a.input,
            Input::Answer {
                id: 3,
                text: "a q y".into(),
                all: false
            }
        );
        a.on_paste("\r\nb\rc");
        let Input::Answer { text, .. } = &a.input else {
            panic!("answer closed")
        };
        assert_eq!(text, "a q y b c");
        let mut d = app(vec![req(4, RequestKind::Command)]);
        d.on_key(ch('n'));
        d.on_paste("x\ny");
        assert_eq!(
            d.input,
            Input::Deny {
                id: 4,
                reason: "x y".into()
            }
        );
    }

    #[test]
    fn status_cleared_by_next_key() {
        let mut a = app(vec![req(3, RequestKind::Question)]);
        a.on_key(ch('y'));
        assert_eq!(a.status, "request #3 is a question; press a to answer");
        a.on_key(ch('j'));
        assert_eq!(a.status, "");
        a.on_key(ch('y'));
        a.on_key(ch('y'));
        assert_eq!(a.status, "request #3 is a question; press a to answer");
    }

    #[test]
    fn page_keys_scroll_detail() {
        let mut a = app(vec![]);
        a.open_detail(
            Detail::Log(RunId::parse("task-1-claude").unwrap()),
            vec!["x".into(); 50],
        );
        assert_eq!(a.detail_scroll, None);
        a.detail_view.set((40, 10));
        a.on_key(key(KeyCode::PageUp));
        assert_eq!(a.detail_scroll, Some(10), "lines above the bottom");
        a.on_key(key(KeyCode::Home));
        assert_eq!(a.detail_scroll, Some(40));
        a.on_key(key(KeyCode::PageDown));
        assert_eq!(a.detail_scroll, Some(30));
        a.on_key(key(KeyCode::End));
        assert_eq!(a.detail_scroll, None);
        a.on_key(key(KeyCode::PageUp));
        a.on_key(key(KeyCode::PageDown));
        assert_eq!(a.detail_scroll, None, "back at the bottom: follow again");
        a.open_detail(Detail::Request(1), vec![]);
        assert_eq!(a.detail_scroll, Some(0));
    }

    #[test]
    fn deny_with_reason() {
        let mut a = app(vec![req(7, RequestKind::Command)]);
        a.on_key(ch('n'));
        type_str(&mut a, "bad");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Action::Decide {
                id: 7,
                verdict: Verdict::Deny(Some("bad".into()))
            }
        );
        a.on_key(ch('n'));
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Action::Decide {
                id: 7,
                verdict: Verdict::Deny(None)
            }
        );
    }

    #[test]
    fn answer_all() {
        let mut a = app(vec![req(3, RequestKind::Question)]);
        a.on_key(ch('A'));
        type_str(&mut a, "ok");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Action::AnswerAll {
                id: 3,
                text: "ok".into()
            }
        );
        a.on_key(ch('a'));
        type_str(&mut a, "x");
        a.on_key(key(KeyCode::Backspace));
        type_str(&mut a, "yes");
        assert_eq!(
            a.on_key(key(KeyCode::Enter)),
            Action::Decide {
                id: 3,
                verdict: Verdict::Answer("yes".into())
            }
        );
    }

    #[test]
    fn empty_answer_not_sent() {
        let mut a = app(vec![req(3, RequestKind::Question)]);
        a.on_key(ch('a'));
        assert_eq!(a.on_key(key(KeyCode::Enter)), Action::None);
        assert_eq!(a.status, "answer is empty");
    }

    #[test]
    fn wrong_key_for_question_sets_status() {
        let mut a = app(vec![req(3, RequestKind::Question)]);
        assert_eq!(a.on_key(ch('y')), Action::None);
        assert_eq!(a.status, "request #3 is a question; press a to answer");
        let mut b = app(vec![req(4, RequestKind::FileChange)]);
        b.on_key(ch('a'));
        assert_eq!(b.status, "request #4 is a file_change; press y or n");
        assert_eq!(b.input, Input::None);
    }

    #[test]
    fn selection_survives_refresh() {
        let mut a = app(vec![
            req(5, RequestKind::Command),
            req(8, RequestKind::Command),
            req(9, RequestKind::Command),
        ]);
        a.on_key(key(KeyCode::Tab));
        a.on_key(key(KeyCode::Tab));
        a.on_key(ch('j'));
        assert_eq!(a.selected_request().unwrap().id, 8);
        a.set_snapshot(snap(vec![
            req(9, RequestKind::Command),
            req(1, RequestKind::Command),
            req(8, RequestKind::Command),
        ]));
        assert_eq!(a.selected_request().unwrap().id, 8);
        a.set_snapshot(snap(vec![
            req(9, RequestKind::Command),
            req(1, RequestKind::Command),
        ]));
        assert_eq!(a.selected_request().unwrap().id, 1);
        a.set_snapshot(snap(vec![]));
        assert!(a.selected_request().is_none());
        a.on_key(ch('j'));
        a.on_key(ch('k'));
        a.set_snapshot(Snapshot {
            view: StatusView {
                plans: vec![],
                tasks: vec![],
                runs: vec![],
            },
            requests: vec![],
        });
        assert!(a.selected_task().is_none());
    }

    #[test]
    fn q_and_ctrl_c_quit() {
        let mut a = app(vec![]);
        assert_eq!(a.on_key(ch('q')), Action::Quit);
        let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(a.on_key(ctrl_c), Action::Quit);
    }
}
