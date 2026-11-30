//! Frame pacing of the terminal loop: how many queued messages to apply
//! before drawing, and when to draw.
//!
//! A large `up` floods the dashboard with log records and events. Drawing
//! a frame per message makes the loop as slow as its renderer and leaves
//! key presses waiting behind the backlog, so the loop:
//!
//! * keeps input (keys, mouse, resize, signals) on its own queue, polled
//!   before the background one (logs, events, RPC results), also between
//!   two messages of a batch;
//! * applies queued messages in batches bounded by [`BATCH_BUDGET`] and
//!   [`BATCH_MAX`], drawing once per batch at most;
//! * draws right after input, and at most every [`FRAME_INTERVAL`] when
//!   only background messages arrived, with a last frame once the stream
//!   goes quiet.
//!
//! [`Pacer`] holds that policy without a terminal or a clock of its own
//! (every method takes `now`), so it is unit-tested as is.

use std::time::{Duration, Instant};

use crate::model::Msg;

/// Longest a batch of queued messages is applied before the loop looks at
/// drawing (and at the timers) again.
pub const BATCH_BUDGET: Duration = Duration::from_millis(8);

/// Most messages applied in one batch.
pub const BATCH_MAX: usize = 4096;

/// Shortest time between two frames drawn for background messages only
/// (about 30 frames a second), from the end of one draw to the next.
pub const FRAME_INTERVAL: Duration = Duration::from_millis(33);

/// What a message is to the loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    /// Keys, mouse, resize, signals: applied first, drawn at once.
    Input,
    /// Everything else: batched, drawn at the frame rate.
    Background,
}

impl Class {
    /// The class of `msg`.
    pub fn of(msg: &Msg) -> Class {
        match msg {
            Msg::Key(_) | Msg::Mouse(_) | Msg::Resize(..) | Msg::Signal(_) => Class::Input,
            Msg::Tick
            | Msg::Event(_)
            | Msg::Status(_)
            | Msg::Rpc(_)
            | Msg::Disconnected
            | Msg::SetView(_)
            | Msg::Log { .. } => Class::Background,
        }
    }
}

/// The limits of a [`Pacer`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Pacing {
    /// See [`BATCH_BUDGET`].
    pub batch_budget: Duration,
    /// See [`BATCH_MAX`].
    pub batch_max: usize,
    /// See [`FRAME_INTERVAL`].
    pub frame_interval: Duration,
}

impl Default for Pacing {
    fn default() -> Self {
        Self {
            batch_budget: BATCH_BUDGET,
            batch_max: BATCH_MAX,
            frame_interval: FRAME_INTERVAL,
        }
    }
}

impl Pacing {
    /// A frame after every message (no batching, no frame cap): the
    /// behaviour the batching replaced, kept to measure against.
    pub fn unbatched() -> Self {
        Self {
            batch_budget: Duration::ZERO,
            batch_max: 1,
            frame_interval: Duration::ZERO,
        }
    }
}

/// What the loop does next ([`Pacer::step`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Apply the next queued message: input first, then (unless
    /// `input_only`) background. Call [`Pacer::drained`] when there is
    /// none, [`Pacer::applied`] otherwise.
    Drain {
        /// Take from the input queue only.
        input_only: bool,
    },
    /// Draw a frame now, then call [`Pacer::drew`].
    Draw,
    /// Wait for a message; with a deadline, come back at that instant at
    /// the latest (a frame is owed).
    Wait(Option<Instant>),
}

/// The batching and frame-rate policy of the terminal loop.
#[derive(Clone, Debug)]
pub struct Pacer {
    cfg: Pacing,
    /// Messages were applied since the last frame.
    dirty: bool,
    /// One of them was input: draw without waiting for the frame interval.
    urgent: bool,
    /// The queues had nothing more when last asked.
    drained: bool,
    /// When the current batch started and how many messages it applied.
    batch: Option<(Instant, usize)>,
    /// When the last draw ended.
    last_draw: Option<Instant>,
}

impl Pacer {
    /// A pacer with nothing applied and nothing drawn.
    pub fn new(cfg: Pacing) -> Self {
        Self {
            cfg,
            dirty: false,
            urgent: false,
            drained: false,
            batch: None,
            last_draw: None,
        }
    }

    /// A message of `class` was applied to the model.
    pub fn applied(&mut self, class: Class, now: Instant) {
        self.dirty = true;
        self.urgent |= class == Class::Input;
        self.drained = false;
        match &mut self.batch {
            Some((_, n)) => *n += 1,
            None => self.batch = Some((now, 1)),
        }
    }

    /// The queues asked by [`Step::Drain`] were empty.
    pub fn drained(&mut self) {
        self.drained = true;
    }

    /// A frame was drawn; `now` is when the draw ended.
    pub fn drew(&mut self, now: Instant) {
        self.dirty = false;
        self.urgent = false;
        self.drained = false;
        self.batch = None;
        self.last_draw = Some(now);
    }

    /// Draw whatever happens next (the screen was cleared or replaced).
    pub fn invalidate(&mut self) {
        self.dirty = true;
        self.urgent = true;
    }

    /// Whether the current batch may take another message.
    fn in_budget(&self, now: Instant) -> bool {
        self.batch.is_none_or(|(start, n)| {
            n < self.cfg.batch_max && now.saturating_duration_since(start) < self.cfg.batch_budget
        })
    }

    /// What to do at `now`.
    pub fn step(&mut self, now: Instant) -> Step {
        if !self.dirty {
            self.batch = None;
            return Step::Wait(None);
        }
        let more = !self.drained && self.in_budget(now);
        if self.urgent {
            // Input: take the input already queued with it (a key repeat,
            // a paste), then draw at once.
            return if more {
                Step::Drain { input_only: true }
            } else {
                Step::Draw
            };
        }
        if more {
            return Step::Drain { input_only: false };
        }
        let due = self
            .last_draw
            .map(|t| t + self.cfg.frame_interval)
            .filter(|at| *at > now);
        match due {
            None => Step::Draw,
            Some(at) => {
                // The batch ends here: the loop looks at input and the
                // timers before the next one.
                self.batch = None;
                self.drained = false;
                Step::Wait(Some(at))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;

    use super::*;

    /// A loop over [`Pacer`] with a virtual clock: applying a message
    /// costs `apply`, drawing a frame costs `draw`.
    struct Sim {
        pacer: Pacer,
        now: Instant,
        apply: Duration,
        draw: Duration,
        /// Background messages queued (their number).
        background: VecDeque<u32>,
        /// Input messages queued.
        input: VecDeque<u32>,
        /// Background messages that arrive later, by time.
        arrivals: VecDeque<(Instant, u32)>,
        /// What happened, in order.
        log: Vec<Did>,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Did {
        Input(u32),
        Background(u32),
        Draw(Duration),
    }

    impl Sim {
        fn new(cfg: Pacing, apply: Duration, draw: Duration) -> Self {
            let now = Instant::now();
            let mut pacer = Pacer::new(cfg);
            // The loop draws its first frame before anything else.
            pacer.drew(now);
            Self {
                pacer,
                now,
                apply,
                draw,
                background: VecDeque::new(),
                input: VecDeque::new(),
                arrivals: VecDeque::new(),
                log: Vec::new(),
            }
        }

        fn since_start(&self, start: Instant) -> Duration {
            self.now - start
        }

        fn take(&mut self, input_only: bool) -> bool {
            if let Some(i) = self.input.pop_front() {
                self.now += self.apply;
                self.pacer.applied(Class::Input, self.now);
                self.log.push(Did::Input(i));
                return true;
            }
            if input_only {
                return false;
            }
            match self.background.pop_front() {
                Some(i) => {
                    self.now += self.apply;
                    self.pacer.applied(Class::Background, self.now);
                    self.log.push(Did::Background(i));
                    true
                }
                None => false,
            }
        }

        /// Run until the pacer waits with nothing queued, nothing to
        /// arrive and no frame owed; `feed` is called before every step
        /// (to queue a message at a given point).
        fn run(&mut self, mut feed: impl FnMut(&mut Sim)) {
            let start = self.now;
            for _ in 0..10_000_000 {
                feed(self);
                while self.arrivals.front().is_some_and(|(at, _)| *at <= self.now) {
                    let (_, i) = self.arrivals.pop_front().unwrap();
                    self.background.push_back(i);
                }
                let arrival = self.arrivals.front().map(|(at, _)| *at);
                match self.pacer.step(self.now) {
                    Step::Drain { input_only } => {
                        if !self.take(input_only) {
                            self.pacer.drained();
                        }
                    }
                    Step::Draw => {
                        self.now += self.draw;
                        self.pacer.drew(self.now);
                        self.log.push(Did::Draw(self.since_start(start)));
                    }
                    // The select: a queued message wins, else sleep until
                    // the next one arrives or the frame is due.
                    Step::Wait(deadline) => {
                        if !self.take(false) {
                            match (deadline, arrival) {
                                (None, None) => return,
                                (Some(a), Some(b)) => self.now = self.now.max(a.min(b)),
                                (Some(a), None) | (None, Some(a)) => self.now = self.now.max(a),
                            }
                        }
                    }
                }
            }
            panic!("the pacer never settled");
        }

        fn draws(&self) -> usize {
            self.log
                .iter()
                .filter(|d| matches!(d, Did::Draw(_)))
                .count()
        }
    }

    const US: Duration = Duration::from_micros(1);
    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn classes() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = Msg::Key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        assert_eq!(Class::of(&key), Class::Input);
        assert_eq!(Class::of(&Msg::Resize(80, 24)), Class::Input);
        assert_eq!(
            Class::of(&Msg::Signal(crate::model::SignalKind::Terminate)),
            Class::Input
        );
        assert_eq!(Class::of(&Msg::Tick), Class::Background);
        assert_eq!(Class::of(&Msg::Disconnected), Class::Background);
    }

    #[test]
    fn idle_waits_without_a_deadline() {
        let mut p = Pacer::new(Pacing::default());
        let t = Instant::now();
        assert_eq!(p.step(t), Step::Wait(None), "nothing applied");
        p.drew(t);
        assert_eq!(p.step(t + MS), Step::Wait(None));
    }

    #[test]
    fn a_flood_draws_far_fewer_frames_than_messages() {
        let n = 50_000;
        let mut s = Sim::new(Pacing::default(), 2 * US, 3 * MS);
        s.background.extend(0..n);
        s.run(|_| {});
        let applied: Vec<u32> = s
            .log
            .iter()
            .filter_map(|d| match d {
                Did::Background(i) => Some(*i),
                _ => None,
            })
            .collect();
        assert_eq!(applied, (0..n).collect::<Vec<_>>(), "all, in order");
        // 50 000 messages at 2 µs are 100 ms of work: a handful of frames.
        assert!(
            (2..=6).contains(&s.draws()),
            "{} draws for {n} messages",
            s.draws()
        );
        assert!(
            matches!(s.log.last(), Some(Did::Draw(_))),
            "the last message is on screen"
        );
    }

    #[test]
    fn background_frames_respect_the_frame_interval() {
        let mut s = Sim::new(Pacing::default(), 5 * US, 2 * MS);
        s.background.extend(0..100_000);
        s.run(|_| {});
        let at: Vec<Duration> = s
            .log
            .iter()
            .filter_map(|d| match d {
                Did::Draw(t) => Some(*t),
                _ => None,
            })
            .collect();
        assert!(at.len() > 5);
        for w in at.windows(2) {
            // From the end of a draw to the start of the next one.
            assert!(w[1] - w[0] >= FRAME_INTERVAL + 2 * MS, "{w:?}");
            // And not starved: a batch budget late at most.
            assert!(
                w[1] - w[0] <= FRAME_INTERVAL + BATCH_BUDGET + 3 * MS,
                "{w:?}"
            );
        }
    }

    #[test]
    fn a_batch_is_bounded_by_count_and_by_time() {
        let t = Instant::now();
        let mut p = Pacer::new(Pacing::default());
        p.drew(t);
        // By count (the clock does not move).
        for _ in 0..BATCH_MAX - 1 {
            p.applied(Class::Background, t);
            assert_eq!(p.step(t), Step::Drain { input_only: false });
        }
        p.applied(Class::Background, t);
        assert_eq!(p.step(t), Step::Wait(Some(t + FRAME_INTERVAL)));
        // A new batch starts after the wait.
        p.applied(Class::Background, t + MS);
        assert_eq!(p.step(t + MS), Step::Drain { input_only: false });
        // By time.
        assert_eq!(
            p.step(t + MS + BATCH_BUDGET),
            Step::Wait(Some(t + FRAME_INTERVAL))
        );
        // Due: draw.
        p.applied(Class::Background, t + FRAME_INTERVAL);
        p.drained();
        assert_eq!(p.step(t + FRAME_INTERVAL), Step::Draw);
    }

    #[test]
    fn input_behind_a_backlog_is_applied_next_and_drawn_at_once() {
        let mut s = Sim::new(Pacing::default(), 2 * US, 3 * MS);
        s.background.extend(0..200_000);
        let mut sent = false;
        s.run(|s| {
            // A key arrives mid-flood, in the middle of a batch.
            if !sent && s.log.len() == 1_234 {
                s.input.push_back(7);
                sent = true;
            }
        });
        let at = s.log.iter().position(|d| *d == Did::Input(7)).unwrap();
        assert_eq!(at, 1_234, "applied before any other queued message");
        assert!(
            matches!(s.log[at + 1], Did::Draw(_)),
            "drawn at once, whatever the frame interval: {:?}",
            &s.log[at - 1..at + 3]
        );
        assert!(
            s.log[at + 2..]
                .iter()
                .any(|d| matches!(d, Did::Background(_))),
            "the backlog goes on afterwards"
        );
    }

    #[test]
    fn queued_input_is_coalesced_into_one_frame() {
        let mut s = Sim::new(Pacing::default(), 2 * US, 3 * MS);
        s.input.extend(0..20);
        s.background.extend(0..10);
        s.run(|_| {});
        let first_draw = s
            .log
            .iter()
            .position(|d| matches!(d, Did::Draw(_)))
            .unwrap();
        assert_eq!(first_draw, 20, "the 20 keys, then a frame: {:?}", s.log);
        assert_eq!(s.draws(), 2, "then one frame for the background");
    }

    #[test]
    fn a_final_frame_follows_the_last_message() {
        // Messages trickle in faster than the frame interval, then stop:
        // the last one is still drawn, once the frame is due.
        let mut s = Sim::new(Pacing::default(), 2 * US, MS);
        let start = s.now;
        s.arrivals
            .extend((0..10u32).map(|i| (start + 5 * MS * i, i)));
        s.run(|_| {});
        let last_msg = s
            .log
            .iter()
            .rposition(|d| matches!(d, Did::Background(_)))
            .unwrap();
        assert!(
            s.log[last_msg + 1..]
                .iter()
                .any(|d| matches!(d, Did::Draw(_))),
            "{:?}",
            s.log
        );
        assert!(s.draws() < 10, "{:?}", s.log);
        assert_eq!(s.pacer.step(s.now), Step::Wait(None), "nothing owed");
    }

    #[test]
    fn unbatched_draws_after_every_message() {
        let mut s = Sim::new(Pacing::unbatched(), 2 * US, 3 * MS);
        s.background.extend(0..100);
        s.run(|_| {});
        assert_eq!(s.draws(), 100);
    }

    #[test]
    fn invalidate_forces_a_frame() {
        let t = Instant::now();
        let mut p = Pacer::new(Pacing::default());
        p.drew(t);
        p.invalidate();
        p.drained();
        assert_eq!(p.step(t), Step::Draw);
    }
}
