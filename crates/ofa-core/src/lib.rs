//! Session state machine for OFA. Pure logic with no I/O, so it can be
//! unit-tested against recorded events: the caller passes in the time and
//! says which processes are still alive.

pub mod usage;

use std::time::{Duration, Instant};

use ofa_protocol::{Event, EventKind, Request, Source};

/// How long a Lost session stays listed before it is dropped.
pub const LOST_FOR: Duration = Duration::from_secs(60);

/// What one session is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    Working,
    NeedsYou,
    Done,
    Failed,
    /// Its process disappeared without a stop or end event, for example after
    /// Ctrl+C or a closed terminal. Without this it would spin forever.
    Lost,
}

/// What the island shows, most urgent first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum IslandState {
    NeedsYou,
    Failed,
    Working,
    Done,
    Idle,
}

impl IslandState {
    /// The state the island shows for a set of sessions: the most urgent one.
    pub fn most_urgent(states: impl IntoIterator<Item = IslandState>) -> IslandState {
        states.into_iter().min().unwrap_or(IslandState::Idle)
    }
}

impl From<SessionState> for IslandState {
    fn from(state: SessionState) -> Self {
        match state {
            SessionState::NeedsYou => IslandState::NeedsYou,
            SessionState::Failed => IslandState::Failed,
            SessionState::Working => IslandState::Working,
            SessionState::Done => IslandState::Done,
            // A lost session is listed in the panel but doesn't light up the island.
            SessionState::Idle | SessionState::Lost => IslandState::Idle,
        }
    }
}

/// Identifies a session across events. Ids are only unique per tool.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SessionKey {
    pub source: Source,
    pub id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Session {
    pub key: SessionKey,
    pub title: Option<String>,
    pub pid: Option<u32>,
    /// The agent's session log, used to notice a refused prompt or Esc.
    pub transcript: Option<String>,
    /// The agent's console window, used to find the terminal window that
    /// shows it.
    pub console_window: Option<u64>,
    pub state: SessionState,
    /// One short line about what is happening, such as the waiting command.
    pub detail: Option<String>,
    /// The whole permission request, while one is waiting.
    pub request: Option<Request>,
    /// When `state` last changed.
    pub since: Instant,
    /// Counts the permission prompts this session has shown. An answer from
    /// the island names the prompt it was for, so a click that arrives after
    /// that prompt was answered elsewhere can't land on the next one.
    pub prompt: u64,
    /// When the turn under way started: your prompt, or the first sign of
    /// work after the session was idle.
    pub turn_started: Option<Instant>,
    /// How long the last turn took, once it has finished or failed.
    pub last_turn: Option<Duration>,
}

/// Every known session, in the order they first appeared.
#[derive(Debug, Default)]
pub struct Store {
    sessions: Vec<Session>,
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    pub fn island_state(&self) -> IslandState {
        IslandState::most_urgent(self.sessions.iter().map(|s| s.state.into()))
    }

    /// Applies one event. Returns whether anything changed.
    pub fn apply(&mut self, event: Event, now: Instant) -> bool {
        let key = SessionKey {
            source: event.source,
            id: event.session_id,
        };
        let index = self.sessions.iter().position(|s| s.key == key);

        if event.kind == EventKind::SessionEnded {
            return match index {
                Some(i) => {
                    self.sessions.remove(i);
                    true
                }
                None => false,
            };
        }

        let session = match index {
            Some(i) => &mut self.sessions[i],
            None => {
                self.sessions.push(Session {
                    key,
                    title: None,
                    pid: None,
                    transcript: None,
                    console_window: None,
                    state: SessionState::Idle,
                    detail: None,
                    request: None,
                    since: now,
                    prompt: 0,
                    turn_started: None,
                    last_turn: None,
                });
                self.sessions.last_mut().expect("just pushed")
            }
        };
        let before = session.clone();

        if event.pid.is_some() {
            session.pid = event.pid;
        }
        if event.title.is_some() {
            session.title = event.title;
        }
        if event.transcript_path.is_some() {
            session.transcript = event.transcript_path;
        }
        if event.console_window.is_some() {
            session.console_window = event.console_window;
        }

        let mut request = None;
        let next = match event.kind {
            // Only creates the session; a late start must not reset its state.
            EventKind::SessionStarted => None,
            EventKind::Working { detail } => Some((SessionState::Working, detail)),
            // Claude Code's permission notice doesn't say what is waiting, but
            // the tool event just before it did, so keep that line.
            EventKind::NeedsYou {
                detail,
                request: asked,
            } => {
                request = asked;
                Some((
                    SessionState::NeedsYou,
                    detail.or_else(|| session.detail.clone()),
                ))
            }
            EventKind::TurnFinished => Some((SessionState::Done, None)),
            EventKind::Failed { detail } => Some((SessionState::Failed, detail)),
            EventKind::SessionEnded => unreachable!("handled above"),
        };

        if let Some((state, detail)) = next {
            session.request = request;
            if state != session.state {
                session.since = now;
                if state == SessionState::NeedsYou {
                    session.prompt += 1;
                }
                let busy = |s| matches!(s, SessionState::Working | SessionState::NeedsYou);
                if busy(state) && !busy(session.state) {
                    session.turn_started = Some(now);
                    session.last_turn = None;
                } else if matches!(state, SessionState::Done | SessionState::Failed) {
                    session.last_turn = session
                        .turn_started
                        .take()
                        .map(|started| now.saturating_duration_since(started));
                }
            }
            session.state = state;
            session.detail = detail;
        }

        index.is_none() || *session != before
    }

    /// Drops Lost sessions after [`LOST_FOR`]. A Done session stays until
    /// you clear it, so a finished turn can't go by unnoticed.
    /// Returns whether anything changed.
    pub fn expire(&mut self, now: Instant) -> bool {
        let mut changed = false;
        self.sessions.retain_mut(|s| {
            let age = now.saturating_duration_since(s.since);
            match s.state {
                SessionState::Lost if age >= LOST_FOR => {
                    changed = true;
                    false
                }
                _ => true,
            }
        });
        changed
    }

    /// Handles sessions whose process has gone. A busy or waiting session
    /// becomes Lost, an idle one is dropped. Done, Failed and Lost keep their
    /// state, so a finished or failed session stays visible.
    /// Returns whether anything changed.
    pub fn reap(&mut self, now: Instant, is_alive: impl Fn(u32) -> bool) -> bool {
        let mut changed = false;
        self.sessions.retain_mut(|s| {
            let Some(pid) = s.pid else { return true };
            match s.state {
                SessionState::Working | SessionState::NeedsYou if !is_alive(pid) => {
                    s.state = SessionState::Lost;
                    s.request = None;
                    s.detail = Some("Process ended without saying goodbye".into());
                    s.since = now;
                    changed = true;
                    true
                }
                SessionState::Idle if !is_alive(pid) => {
                    changed = true;
                    false
                }
                _ => true,
            }
        });
        changed
    }

    /// The session that has waited longest for an answer, and its prompt.
    /// The keyboard shortcuts answer this one.
    pub fn longest_waiting(&self) -> Option<(SessionKey, u64)> {
        self.sessions
            .iter()
            .filter(|s| s.state == SessionState::NeedsYou)
            .min_by_key(|s| s.since)
            .map(|s| (s.key.clone(), s.prompt))
    }

    /// Whether `prompt` is the one `key` is waiting on right now.
    pub fn is_waiting_on(&self, key: &SessionKey, prompt: u64) -> bool {
        self.sessions
            .iter()
            .any(|s| &s.key == key && s.state == SessionState::NeedsYou && s.prompt == prompt)
    }

    /// You answered the prompt from the island. Either way the agent carries
    /// on at once: an allowed tool runs (which the agent only reports once it
    /// finishes), and a denied one is reported back to the agent, which then
    /// decides what to do next. So the session shows Working straight away.
    /// Does nothing unless that exact prompt is still waiting. Returns
    /// whether anything changed.
    pub fn answered(&mut self, key: &SessionKey, prompt: u64, allowed: bool, now: Instant) -> bool {
        if !self.is_waiting_on(key, prompt) {
            return false;
        }
        let s = self
            .sessions
            .iter_mut()
            .find(|s| &s.key == key)
            .expect("checked above");
        s.state = SessionState::Working;
        s.request = None;
        if !allowed {
            s.detail = None;
        }
        s.since = now;
        true
    }

    /// The agent stopped mid-turn because you refused a prompt or pressed
    /// Esc. It sends no event for that, so the caller spots it another way.
    /// A busy or waiting session goes back to Idle; others are left alone.
    /// Returns whether anything changed.
    pub fn interrupt(&mut self, key: &SessionKey, now: Instant) -> bool {
        let Some(s) = self.sessions.iter_mut().find(|s| &s.key == key) else {
            return false;
        };
        if !matches!(s.state, SessionState::Working | SessionState::NeedsYou) {
            return false;
        }
        s.state = SessionState::Idle;
        s.detail = None;
        s.request = None;
        s.turn_started = None;
        s.since = now;
        true
    }

    /// You have seen a Done session: it goes back to Idle and leaves the
    /// list, but is kept, since its agent is still running. Returns whether
    /// it was Done.
    pub fn seen(&mut self, key: &SessionKey, now: Instant) -> bool {
        let Some(s) = self.sessions.iter_mut().find(|s| &s.key == key) else {
            return false;
        };
        if s.state != SessionState::Done {
            return false;
        }
        s.state = SessionState::Idle;
        s.detail = None;
        s.since = now;
        true
    }

    /// Clears a Failed or Lost session you have seen. Returns whether it existed.
    pub fn dismiss(&mut self, key: &SessionKey) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| &s.key != key);
        self.sessions.len() != before
    }
}

#[cfg(test)]
mod tests {
    use super::IslandState::*;
    use super::*;

    fn event(id: &str, kind: EventKind) -> Event {
        Event {
            source: Source::ClaudeCode,
            session_id: id.into(),
            pid: None,
            title: None,
            transcript_path: None,
            console_window: None,
            kind,
        }
    }

    fn working(detail: &str) -> EventKind {
        EventKind::Working {
            detail: Some(detail.into()),
        }
    }

    fn needs_you(detail: &str) -> EventKind {
        EventKind::NeedsYou {
            detail: Some(detail.into()),
            request: None,
        }
    }

    fn state_of(store: &Store, id: &str) -> Option<SessionState> {
        store
            .sessions()
            .iter()
            .find(|s| s.key.id == id)
            .map(|s| s.state)
    }

    fn key(id: &str) -> SessionKey {
        SessionKey {
            source: Source::ClaudeCode,
            id: id.into(),
        }
    }

    #[test]
    fn empty_is_idle() {
        assert_eq!(IslandState::most_urgent([]), Idle);
        assert_eq!(Store::new().island_state(), Idle);
    }

    #[test]
    fn needs_you_beats_everything() {
        assert_eq!(
            IslandState::most_urgent([Done, Working, NeedsYou, Failed]),
            NeedsYou
        );
        assert_eq!(IslandState::most_urgent([Done, Working, Failed]), Failed);
        assert_eq!(IslandState::most_urgent([Idle, Done, Working]), Working);
    }

    #[test]
    fn a_full_turn_with_a_permission_prompt() {
        let t = Instant::now();
        let mut store = Store::new();

        assert!(store.apply(event("a", EventKind::SessionStarted), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Idle));
        assert_eq!(store.island_state(), Idle);

        store.apply(event("a", working("Reading src/lib.rs")), t);
        assert_eq!(store.island_state(), Working);

        store.apply(event("a", needs_you("npm test")), t);
        assert_eq!(store.island_state(), NeedsYou);
        assert_eq!(store.sessions()[0].detail.as_deref(), Some("npm test"));

        // Answered, in the terminal or the pill: the tool runs.
        store.apply(event("a", working("npm test")), t);
        assert_eq!(store.island_state(), Working);

        store.apply(event("a", EventKind::TurnFinished), t);
        assert_eq!(store.island_state(), Done);
        assert_eq!(store.sessions()[0].detail, None);

        store.apply(event("a", EventKind::SessionEnded), t);
        assert!(store.sessions().is_empty());
    }

    #[test]
    fn a_prompt_without_detail_keeps_the_waiting_command() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("npm test")), t);
        store.apply(
            event(
                "a",
                EventKind::NeedsYou {
                    detail: None,
                    request: None,
                },
            ),
            t,
        );
        assert_eq!(store.sessions()[0].state, SessionState::NeedsYou);
        assert_eq!(store.sessions()[0].detail.as_deref(), Some("npm test"));
    }

    #[test]
    fn the_first_event_can_be_anything() {
        let mut store = Store::new();
        assert!(store.apply(event("a", needs_you("rm -rf build")), Instant::now()));
        assert_eq!(state_of(&store, "a"), Some(SessionState::NeedsYou));
    }

    #[test]
    fn a_late_session_start_does_not_reset_a_busy_session() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("x")), t);
        assert!(!store.apply(event("a", EventKind::SessionStarted), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Working));
    }

    #[test]
    fn apply_reports_whether_anything_changed() {
        let t = Instant::now();
        let mut store = Store::new();
        assert!(store.apply(event("a", working("x")), t));
        assert!(!store.apply(event("a", working("x")), t));
        assert!(store.apply(event("a", working("y")), t));
        assert!(!store.apply(event("gone", EventKind::SessionEnded), t));
    }

    #[test]
    fn pid_and_title_stick_until_replaced() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut first = event("a", EventKind::SessionStarted);
        first.pid = Some(10);
        first.title = Some("one-for-all".into());
        store.apply(first, t);
        store.apply(event("a", working("x")), t);
        let s = &store.sessions()[0];
        assert_eq!((s.pid, s.title.as_deref()), (Some(10), Some("one-for-all")));
    }

    #[test]
    fn island_shows_the_most_urgent_session() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("x")), t);
        store.apply(event("b", EventKind::TurnFinished), t);
        assert_eq!(store.island_state(), Working);
        store.apply(event("c", needs_you("y")), t);
        assert_eq!(store.island_state(), NeedsYou);
        store.apply(event("c", EventKind::SessionEnded), t);
        assert_eq!(store.island_state(), Working);
    }

    #[test]
    fn done_stays_until_you_have_seen_it() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", EventKind::TurnFinished), t);
        assert!(!store.expire(t + Duration::from_secs(24 * 60 * 60)));
        assert_eq!(store.island_state(), Done);

        assert!(store.seen(&key("a"), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Idle));
        assert_eq!(store.island_state(), Idle);
        // Seeing it again, or a session that isn't Done, changes nothing.
        assert!(!store.seen(&key("a"), t));
        store.apply(event("a", working("x")), t);
        assert!(!store.seen(&key("a"), t));
        assert!(!store.seen(&key("missing"), t));
    }

    #[test]
    fn refusing_a_prompt_or_pressing_esc_goes_idle() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", needs_you("rm build")), t);
        assert!(store.interrupt(&key("a"), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Idle));
        assert_eq!(store.sessions()[0].detail, None);
        assert_eq!(store.island_state(), Idle);

        store.apply(event("a", working("x")), t);
        assert!(store.interrupt(&key("a"), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Idle));
    }

    #[test]
    fn an_interrupt_leaves_finished_sessions_alone() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", EventKind::TurnFinished), t);
        assert!(!store.interrupt(&key("a"), t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Done));
        assert!(!store.interrupt(&key("missing"), t));
    }

    #[test]
    fn the_transcript_path_sticks() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut first = event("a", EventKind::SessionStarted);
        first.transcript_path = Some("C:/t/a.jsonl".into());
        store.apply(first, t);
        store.apply(event("a", working("x")), t);
        assert_eq!(
            store.sessions()[0].transcript.as_deref(),
            Some("C:/t/a.jsonl")
        );
    }

    #[test]
    fn the_console_window_sticks() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut first = event("a", EventKind::SessionStarted);
        first.console_window = Some(460_822);
        store.apply(first, t);
        store.apply(event("a", working("x")), t);
        assert_eq!(store.sessions()[0].console_window, Some(460_822));
    }

    fn prompt_of(store: &Store, id: &str) -> u64 {
        store
            .sessions()
            .iter()
            .find(|s| s.key.id == id)
            .unwrap()
            .prompt
    }

    #[test]
    fn each_new_prompt_gets_a_new_number() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("x")), t);
        assert_eq!(prompt_of(&store, "a"), 0);
        store.apply(event("a", needs_you("one")), t);
        assert_eq!(prompt_of(&store, "a"), 1);
        // A repeat of the same prompt's event isn't a new prompt.
        store.apply(
            event(
                "a",
                EventKind::NeedsYou {
                    detail: None,
                    request: None,
                },
            ),
            t,
        );
        assert_eq!(prompt_of(&store, "a"), 1);
        store.apply(event("a", working("one")), t);
        store.apply(event("a", needs_you("two")), t);
        assert_eq!(prompt_of(&store, "a"), 2);
    }

    #[test]
    fn allowing_from_the_island_shows_working_at_once() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", needs_you("npm test")), t);
        assert!(store.answered(&key("a"), 1, true, t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Working));
        assert_eq!(store.sessions()[0].detail.as_deref(), Some("npm test"));
    }

    #[test]
    fn denying_from_the_island_lets_the_agent_carry_on() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", needs_you("rm -rf build")), t);
        assert!(store.answered(&key("a"), 1, false, t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Working));
        assert_eq!(store.sessions()[0].detail, None);
    }

    #[test]
    fn a_late_answer_never_lands_on_a_newer_prompt() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", needs_you("one")), t);
        // Answered in the terminal, and the next prompt is already up.
        store.apply(event("a", working("one")), t);
        store.apply(event("a", needs_you("two")), t);
        assert!(!store.is_waiting_on(&key("a"), 1));
        assert!(!store.answered(&key("a"), 1, true, t));
        assert_eq!(state_of(&store, "a"), Some(SessionState::NeedsYou));
        assert!(!store.answered(&key("missing"), 1, true, t));
    }

    #[test]
    fn shortcuts_answer_the_longest_waiting_session() {
        let t = Instant::now();
        let mut store = Store::new();
        assert_eq!(store.longest_waiting(), None);
        store.apply(event("late", needs_you("x")), t + Duration::from_secs(5));
        store.apply(event("early", needs_you("y")), t);
        store.apply(event("busy", working("z")), t);
        assert_eq!(store.longest_waiting(), Some((key("early"), 1)));
    }

    #[test]
    fn failed_stays_until_dismissed() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(
            event(
                "a",
                EventKind::Failed {
                    detail: Some("API error".into()),
                },
            ),
            t,
        );
        assert!(!store.expire(t + Duration::from_secs(3600)));
        assert!(!store.reap(t, |_| false));
        assert_eq!(store.island_state(), Failed);
        assert!(store.dismiss(&key("a")));
        assert!(!store.dismiss(&key("a")));
        assert_eq!(store.island_state(), Idle);
    }

    #[test]
    fn a_vanished_busy_session_is_lost_then_dropped() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut e = event("a", needs_you("x"));
        e.pid = Some(42);
        store.apply(e, t);

        assert!(!store.reap(t, |_| true));
        assert!(store.reap(t, |pid| pid != 42));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Lost));
        // Lost is listed but doesn't light up the island.
        assert_eq!(store.island_state(), Idle);
        // Reaping again changes nothing.
        assert!(!store.reap(t, |_| false));

        assert!(!store.expire(t + LOST_FOR - Duration::from_millis(1)));
        assert!(store.expire(t + LOST_FOR));
        assert!(store.sessions().is_empty());
    }

    #[test]
    fn a_vanished_idle_session_is_dropped_at_once() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut e = event("a", EventKind::SessionStarted);
        e.pid = Some(7);
        store.apply(e, t);
        assert!(store.reap(t, |_| false));
        assert!(store.sessions().is_empty());
    }

    #[test]
    fn sessions_without_a_pid_are_never_reaped() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("x")), t);
        assert!(!store.reap(t, |_| false));
        assert_eq!(state_of(&store, "a"), Some(SessionState::Working));
    }

    #[test]
    fn a_lost_session_comes_back_if_it_speaks_again() {
        let t = Instant::now();
        let mut store = Store::new();
        let mut e = event("a", working("x"));
        e.pid = Some(1);
        store.apply(e, t);
        store.reap(t, |_| false);
        store.apply(event("a", working("y")), t);
        assert_eq!(state_of(&store, "a"), Some(SessionState::Working));
    }

    #[test]
    fn the_whole_request_shows_only_while_it_waits() {
        let t = Instant::now();
        let mut store = Store::new();
        let request = Request {
            tool: "Bash".into(),
            file: None,
            format: ofa_protocol::RequestFormat::Command,
            body: "npm test\nnpm run lint".into(),
            truncated: false,
            reason: Some("Run the checks".into()),
        };
        store.apply(event("a", working("npm test")), t);
        store.apply(
            event(
                "a",
                EventKind::NeedsYou {
                    detail: None,
                    request: Some(request.clone()),
                },
            ),
            t,
        );
        assert_eq!(store.sessions()[0].request.as_ref(), Some(&request));

        let key = store.sessions()[0].key.clone();
        assert!(store.answered(&key, 1, true, t));
        assert_eq!(store.sessions()[0].request, None);

        // A prompt answered in the terminal clears it too.
        store.apply(
            event(
                "a",
                EventKind::NeedsYou {
                    detail: None,
                    request: Some(request),
                },
            ),
            t,
        );
        store.apply(event("a", working("npm test")), t);
        assert_eq!(store.sessions()[0].request, None);
    }

    #[test]
    fn a_finished_turn_knows_how_long_it_took() {
        let t = Instant::now();
        let secs = Duration::from_secs;
        let mut store = Store::new();
        store.apply(event("a", EventKind::SessionStarted), t);
        store.apply(event("a", working("Thinking")), t + secs(1));
        // Waiting on you and working again are all part of the same turn.
        store.apply(event("a", needs_you("npm test")), t + secs(5));
        store.apply(event("a", working("npm test")), t + secs(30));
        assert_eq!(store.sessions()[0].last_turn, None);
        store.apply(event("a", EventKind::TurnFinished), t + secs(91));
        assert_eq!(store.sessions()[0].last_turn, Some(secs(90)));

        // The next prompt starts a new turn, and a failure ends it too.
        store.apply(event("a", working("Thinking")), t + secs(100));
        assert_eq!(store.sessions()[0].last_turn, None);
        store.apply(
            event(
                "a",
                EventKind::Failed {
                    detail: Some("Hit the rate limit".into()),
                },
            ),
            t + secs(103),
        );
        assert_eq!(store.sessions()[0].last_turn, Some(secs(3)));
    }

    #[test]
    fn a_stopped_turn_has_no_duration() {
        let t = Instant::now();
        let mut store = Store::new();
        store.apply(event("a", working("Thinking")), t);
        let key = store.sessions()[0].key.clone();
        store.interrupt(&key, t + Duration::from_secs(4));
        store.apply(
            event("a", EventKind::TurnFinished),
            t + Duration::from_secs(9),
        );
        assert_eq!(store.sessions()[0].last_turn, None);
    }
}
