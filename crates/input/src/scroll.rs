//! Mouse wheel -> one finger that stays down for the whole scroll.
//!
//! Every wheel step adds distance; the finger glides after it and lifts once
//! the wheel has been still for a moment, resting first so nothing flings.
//! Positions follow from the time that has passed, so after a stall the next
//! move goes to where the finger should be by then. No clock and no I/O here:
//! `device` calls [`Scroller::tick`] and sends what comes back.

/// What to send. Panel coordinates, 0..1.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Finger {
    /// In contact at this point (the first one is the touch-down).
    At(f64, f64),
    /// Lifted at this point.
    Up(f64, f64),
}

/// How often to call [`Scroller::tick`] while [`Scroller::active`].
pub const TICK_US: u64 = 8_000;

/// The finger closes in on its target by 63 % in this time.
const GLIDE_US: f64 = 35_000.0;
/// Panels per second; a fast wheel must not make the finger jump.
const MAX_SPEED: f64 = 6.0;
/// Further than this is not queued (a free-spinning wheel).
const MAX_AHEAD: f64 = 4.0;
/// Lift this long after the last wheel step...
const LIFT_AFTER_US: u64 = 100_000;
/// ...having rested this long, so the content doesn't fling.
const REST_US: u64 = 50_000;
/// At an edge with more to come the finger rests this long, and touches
/// again soon after.
const EDGE_REST_US: u64 = 24_000;
const REPLACE_US: u64 = 16_000;
/// The least a finger moves: iOS takes less for a tap.
const MIN_TRAVEL: f64 = 0.015;
/// A touchpad's small steps are collected this long for `MIN_TRAVEL`; less
/// than `TINY` in all is noise.
const COLLECT_US: u64 = 60_000;
const TINY: f64 = 0.003;
/// iOS drops what a finger moves until it takes it for a drag. An iPad
/// dropped 50 of 123 points and 55 of 369: about the first two moves of a
/// fast start. So each contact starts slowly, with this many points extra.
const LEAD_PT: f64 = 15.0;
const LEAD_STEP_PT: f64 = 5.0;
/// Stay away from the edges, where system gestures start.
const MARGIN: f64 = 0.05;
/// A finger goes down with at least this much room ahead of it; without any
/// it would not move, which is a tap.
const ROOM: f64 = 0.15;
/// In a long scroll it goes down again this far from the edge behind it: as
/// far back as it can be without landing on a bar at the top or bottom.
const BACK: f64 = 0.15;
const DONE: f64 = 0.0005;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Idle,
    /// Collecting small steps; the finger isn't down yet.
    Collecting,
    Down,
    /// Stopped at an edge of the panel with distance left.
    AtEdge { since: u64 },
    /// Lifted at an edge, about to touch again further back.
    Replacing { since: u64 },
}

/// A finished scroll, for the log.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Burst {
    pub steps: u32,
    /// Panels travelled, all directions added up.
    pub distance: f64,
    pub us: u64,
    /// Times the finger was put down again.
    pub replaced: u32,
}

#[derive(Debug)]
pub struct Scroller {
    /// The panel in points.
    size: (f64, f64),
    phase: Phase,
    /// Where the pointer was when the scroll began.
    anchor: (f64, f64),
    pos: (f64, f64),
    left: (f64, f64),
    /// What this contact still has to move slowly.
    lead: f64,
    /// Furthest this contact got from where it went down.
    reach: f64,
    down_at: (f64, f64),
    last_wheel: u64,
    last_move: u64,
    last_tick: u64,
    began: u64,
    burst: Burst,
    finished: Option<Burst>,
}

impl Scroller {
    /// `size`: the panel in points, in its own direction.
    pub fn new(size: (f64, f64)) -> Self {
        Self {
            size,
            phase: Phase::Idle,
            anchor: (0.0, 0.0),
            pos: (0.0, 0.0),
            left: (0.0, 0.0),
            lead: 0.0,
            reach: 0.0,
            down_at: (0.0, 0.0),
            last_wheel: 0,
            last_move: 0,
            last_tick: 0,
            began: 0,
            burst: Burst { steps: 0, distance: 0.0, us: 0, replaced: 0 },
            finished: None,
        }
    }
}

fn len(v: (f64, f64)) -> f64 {
    v.0.hypot(v.1)
}

fn inside(v: f64) -> f64 {
    v.clamp(MARGIN, 1.0 - MARGIN)
}

impl Scroller {
    pub fn active(&self) -> bool {
        self.phase != Phase::Idle
    }

    /// The scroll that just ended, once.
    pub fn take_finished(&mut self) -> Option<Burst> {
        self.finished.take()
    }

    /// A wheel step with the pointer at `at`, moving the content by `by`.
    pub fn wheel(&mut self, now: u64, at: (f64, f64), by: (f64, f64)) {
        if !(by.0.is_finite() && by.1.is_finite()) || by == (0.0, 0.0) {
            return;
        }
        if self.phase == Phase::Idle {
            let anchor = (inside(at.0), inside(at.1));
            *self = Self {
                phase: Phase::Collecting,
                anchor,
                pos: anchor,
                last_tick: now,
                began: now,
                finished: self.finished,
                ..Self::new(self.size)
            };
        }
        self.burst.steps += 1;
        self.last_wheel = now;
        if self.left.0 * by.0 + self.left.1 * by.1 < 0.0 {
            // The other way: at once, not after what was still to come.
            self.left = by;
            if matches!(self.phase, Phase::AtEdge { .. }) {
                self.phase = Phase::Down;
            }
        } else {
            self.left = (self.left.0 + by.0, self.left.1 + by.1);
        }
        let ahead = len(self.left);
        if ahead > MAX_AHEAD {
            self.left = (self.left.0 * MAX_AHEAD / ahead, self.left.1 * MAX_AHEAD / ahead);
        }
    }

    /// Advance to `now`, adding what to send to `out`.
    pub fn tick(&mut self, now: u64, out: &mut Vec<Finger>) {
        let dt = now.saturating_sub(self.last_tick);
        self.last_tick = now;
        match self.phase {
            Phase::Idle => {}
            Phase::Collecting => {
                let ahead = len(self.left);
                if ahead < MIN_TRAVEL {
                    if now.saturating_sub(self.last_wheel) < COLLECT_US {
                        return;
                    }
                    if ahead < TINY {
                        self.phase = Phase::Idle;
                        return;
                    }
                    self.left = (self.left.0 * MIN_TRAVEL / ahead, self.left.1 * MIN_TRAVEL / ahead);
                }
                self.touch_down(now, self.with_room(1.0 - MARGIN - ROOM), out);
            }
            Phase::Down => self.glide(now, dt, out),
            Phase::AtEdge { since } => {
                let more = self.left != (0.0, 0.0);
                if now.saturating_sub(since) >= if more { EDGE_REST_US } else { REST_US } {
                    self.lift(out);
                    if self.left == (0.0, 0.0) { self.finish(now) } else { self.phase = Phase::Replacing { since: now } }
                }
            }
            Phase::Replacing { since } => {
                if now.saturating_sub(since) >= REPLACE_US {
                    self.burst.replaced += 1;
                    self.touch_down(now, self.with_room(BACK), out);
                }
            }
        }
    }

    /// Something else begins (a press, a key, the window loses focus): the
    /// finger is lifted now and nothing stays pending.
    pub fn cancel(&mut self, now: u64, out: &mut Vec<Finger>) {
        if matches!(self.phase, Phase::Down | Phase::AtEdge { .. }) {
            if self.reach < MIN_TRAVEL {
                // Lifting here would be a tap on whatever is there.
                let l = len(self.left);
                let d = if l > 0.0 { (self.left.0 / l, self.left.1 / l) } else { (0.0, 1.0) };
                let step = |p: f64, d: f64| {
                    let q = p + d * 2.0 * MIN_TRAVEL;
                    if (0.0..=1.0).contains(&q) { q } else { p - d * 2.0 * MIN_TRAVEL }
                };
                self.pos = (step(self.pos.0, d.0), step(self.pos.1, d.1));
                out.push(Finger::At(self.pos.0, self.pos.1));
            }
            out.push(Finger::Up(self.pos.0, self.pos.1));
        }
        if self.active() {
            self.finish(now);
        }
    }

    fn touch_down(&mut self, now: u64, p: (f64, f64), out: &mut Vec<Finger>) {
        self.phase = Phase::Down;
        self.pos = p;
        self.down_at = p;
        self.reach = 0.0;
        let ahead = len(self.left);
        if ahead > 0.0 {
            self.lead = LEAD_PT / self.points_per_unit();
            self.left = (self.left.0 * (1.0 + self.lead / ahead), self.left.1 * (1.0 + self.lead / ahead));
        }
        self.last_move = now;
        out.push(Finger::At(p.0, p.1));
    }

    fn glide(&mut self, now: u64, dt: u64, out: &mut Vec<Finger>) {
        let ahead = len(self.left);
        if ahead > 0.0 {
            let share = if ahead <= DONE { 1.0 } else { 1.0 - (-(dt as f64) / GLIDE_US).exp() };
            let mut part = share.min(MAX_SPEED * dt as f64 / 1e6 / ahead);
            if self.lead > 1e-9 {
                part = ((LEAD_STEP_PT / self.points_per_unit()).min(self.lead) / ahead).min(1.0);
                self.lead -= part * ahead;
            }
            let step = (self.left.0 * part, self.left.1 * part);
            // As far as the panel goes, keeping the direction.
            let fits = |p: f64, d: f64| {
                let q = p + d;
                if q == inside(q) { 1.0 } else { ((inside(q) - p) / d).clamp(0.0, 1.0) }
            };
            let k = fits(self.pos.0, step.0).min(fits(self.pos.1, step.1));
            let step = (step.0 * k, step.1 * k);
            if step != (0.0, 0.0) {
                self.pos = (self.pos.0 + step.0, self.pos.1 + step.1);
                self.left = if part >= 1.0 && k >= 1.0 { (0.0, 0.0) } else { (self.left.0 - step.0, self.left.1 - step.1) };
                self.burst.distance += len(step);
                self.reach = self.reach.max(len((self.pos.0 - self.down_at.0, self.pos.1 - self.down_at.1)));
                self.last_move = now;
                out.push(Finger::At(self.pos.0, self.pos.1));
            }
            if k < 1.0 {
                self.phase = Phase::AtEdge { since: now };
            }
        } else if now.saturating_sub(self.last_wheel) >= LIFT_AFTER_US && now.saturating_sub(self.last_move) >= REST_US {
            self.lift(out);
            self.finish(now);
        }
    }

    /// Points in one panel unit along the way the finger is going.
    fn points_per_unit(&self) -> f64 {
        let l = len(self.left);
        len((self.left.0 / l * self.size.0, self.left.1 / l * self.size.1))
    }

    /// Where the pointer was, or further back: at most `from` along the way
    /// the finger is going.
    fn with_room(&self, from: f64) -> (f64, f64) {
        let place = |anchor: f64, d: f64| {
            if d > 0.0 {
                anchor.min(from)
            } else if d < 0.0 {
                anchor.max(1.0 - from)
            } else {
                anchor
            }
        };
        (place(self.anchor.0, self.left.0), place(self.anchor.1, self.left.1))
    }

    fn lift(&mut self, out: &mut Vec<Finger>) {
        // Once more where it rested: that is what tells iOS it had stopped.
        out.push(Finger::At(self.pos.0, self.pos.1));
        out.push(Finger::Up(self.pos.0, self.pos.1));
    }

    fn finish(&mut self, now: u64) {
        self.phase = Phase::Idle;
        self.left = (0.0, 0.0);
        self.finished = Some(Burst { us: now.saturating_sub(self.began), ..self.burst });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOTCH: f64 = 0.12;
    /// A square panel, to keep the sums simple.
    const LEAD: f64 = LEAD_PT / 1000.0;
    const LEAD_STEP: f64 = LEAD_STEP_PT / 1000.0;

    struct Rig {
        s: Scroller,
        now: u64,
        sent: Vec<(u64, Finger)>,
    }

    impl Rig {
        fn new() -> Self {
            Self { s: Scroller::new((1000.0, 1000.0)), now: 1_000_000, sent: Vec::new() }
        }
        fn tick(&mut self) {
            let mut out = Vec::new();
            self.s.tick(self.now, &mut out);
            self.sent.extend(out.into_iter().map(|f| (self.now, f)));
        }
        fn wheel(&mut self, at: (f64, f64), by: (f64, f64)) {
            self.s.wheel(self.now, at, by);
            self.tick();
        }
        fn run(&mut self, ms: u64) {
            let end = self.now + ms * 1000;
            while self.now < end {
                self.now += TICK_US;
                self.tick();
            }
        }
        fn cancel(&mut self) {
            let mut out = Vec::new();
            self.s.cancel(self.now, &mut out);
            self.sent.extend(out.into_iter().map(|f| (self.now, f)));
        }
        /// Each contact as its points; panics if one isn't lifted in place.
        fn contacts(&self) -> Vec<Vec<(f64, f64)>> {
            let (mut all, mut cur) = (Vec::new(), Vec::new());
            for (_, f) in &self.sent {
                match *f {
                    Finger::At(x, y) => cur.push((x, y)),
                    Finger::Up(x, y) => {
                        assert_eq!(cur.last(), Some(&(x, y)), "lifted where it was");
                        all.push(std::mem::take(&mut cur));
                    }
                }
            }
            assert!(cur.is_empty(), "finger left down");
            for c in &all {
                let furthest = c.iter().map(|p| len((p.0 - c[0].0, p.1 - c[0].1))).fold(0.0, f64::max);
                assert!(furthest >= MIN_TRAVEL - 1e-9, "a tap: {c:?}");
            }
            all
        }
        /// How far the content moved in all: the finger, less each lead.
        fn moved(&self) -> (f64, f64) {
            self.contacts().iter().fold((0.0, 0.0), |a, c| {
                let (s, e) = (c[0], c[c.len() - 1]);
                let d = (e.0 - s.0, e.1 - s.1);
                let k = if len(d) > 0.0 { 1.0 - LEAD / len(d) } else { 0.0 };
                (a.0 + d.0 * k, a.1 + d.1 * k)
            })
        }
    }

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn one_notch_is_one_smooth_drag() {
        let mut r = Rig::new();
        r.wheel((0.5, 0.5), (0.0, -NOTCH));
        r.run(400);
        let c = r.contacts();
        assert_eq!(c.len(), 1);
        assert!(close(r.moved().1, -NOTCH));
        assert!(c[0].windows(2).all(|w| w[1].1 <= w[0].1), "one way only");
        assert!(!r.s.active());
        // At rest before it lifts.
        let up = r.sent.last().unwrap().0;
        let still = r.sent.iter().filter(|(t, _)| up - t < REST_US).all(|(_, f)| matches!(f, Finger::At(_, y) | Finger::Up(_, y) if close(*y, 0.5 - NOTCH - LEAD)));
        assert!(still);
        assert!((100_000..300_000).contains(&(up - 1_000_000)), "lifts soon after");
    }

    #[test]
    fn a_burst_keeps_one_finger_down_and_loses_nothing() {
        let mut r = Rig::new();
        for _ in 0..6 {
            r.wheel((0.5, 0.9), (0.0, -NOTCH));
            r.run(40);
        }
        r.run(500);
        assert_eq!(r.contacts().len(), 1);
        assert!(close(r.moved().1, -6.0 * NOTCH), "the last notches count too");
        let b = r.s.take_finished().unwrap();
        assert_eq!((b.steps, b.replaced), (6, 0));
        assert!(close(b.distance, 6.0 * NOTCH + LEAD));
        assert_eq!(r.s.take_finished(), None);
        // Nothing left over for the next scroll.
        r.sent.clear();
        r.wheel((0.5, 0.5), (0.0, NOTCH));
        r.run(400);
        assert!(close(r.moved().1, NOTCH));
    }

    #[test]
    fn a_contact_starts_slowly_enough_to_lose_little() {
        let mut r = Rig::new();
        r.wheel((0.5, 0.5), (0.0, -NOTCH));
        r.run(400);
        let c = &r.contacts()[0];
        for w in c.windows(2).take(3) {
            assert!(close(w[0].1 - w[1].1, LEAD_STEP));
        }
        assert!(c[3].1 - c[4].1 > LEAD_STEP, "then at full speed");
        // As many points on an iPad, whichever way it is held.
        for (by, pt) in [((NOTCH, 0.0), 1024.0), ((0.0, NOTCH), 1366.0)] {
            let mut r = Rig::new();
            r.s = Scroller::new((1024.0, 1366.0));
            r.wheel((0.5, 0.5), by);
            r.run(400);
            let c = &r.contacts()[0];
            let far = c[c.len() - 1].0 - c[0].0 + c[c.len() - 1].1 - c[0].1;
            assert!(close(far * pt, NOTCH * pt + LEAD_PT));
        }
    }

    #[test]
    fn turning_round_applies_at_once() {
        let mut r = Rig::new();
        for _ in 0..3 {
            r.wheel((0.5, 0.5), (0.0, -NOTCH));
        }
        r.run(24);
        let before = r.sent.len();
        r.wheel((0.5, 0.5), (0.0, NOTCH));
        r.run(8);
        let y = |f: &Finger| match *f {
            Finger::At(_, y) | Finger::Up(_, y) => y,
        };
        assert!(y(&r.sent.last().unwrap().1) > y(&r.sent[before - 1].1), "moves back right away");
        r.run(500);
        assert_eq!(r.contacts().len(), 1);
    }

    #[test]
    fn at_the_edge_the_finger_goes_back_without_losing_distance() {
        for (at, by) in [((0.5, 0.2), (0.0, -NOTCH)), ((0.5, 0.97), (0.0, NOTCH)), ((0.1, 0.5), (-NOTCH, 0.0))] {
            let mut r = Rig::new();
            for _ in 0..12 {
                r.wheel(at, by);
                r.run(24);
            }
            r.run(3000);
            let m = r.moved();
            assert!(close(m.0, 12.0 * by.0) && close(m.1, 12.0 * by.1), "{m:?}");
            let c = r.contacts();
            assert!((2..=3).contains(&c.len()), "{}", c.len());
            assert!(c.iter().flatten().all(|p| p.0 == inside(p.0) && p.1 == inside(p.1)));
            // Every contact rests before it lifts, so none flings.
            let ups = r.sent.iter().enumerate().filter(|(_, (_, f))| matches!(f, Finger::Up(..)));
            for (i, (t, _)) in ups {
                assert!(t - r.sent[i - 2].0 >= EDGE_REST_US);
            }
        }
    }

    #[test]
    fn small_touchpad_steps_add_up_and_never_tap() {
        let mut r = Rig::new();
        for _ in 0..40 {
            r.wheel((0.5, 0.5), (0.0, 0.004));
            r.run(8);
        }
        r.run(500);
        assert_eq!(r.contacts().len(), 1);
        assert!(close(r.moved().1, 0.16));
        // One lonely small step still scrolls, enough not to be a tap.
        let mut r = Rig::new();
        r.wheel((0.5, 0.5), (0.0, 0.006));
        r.run(500);
        assert!(close(r.moved().1, MIN_TRAVEL));
        // Noise does nothing at all.
        let mut r = Rig::new();
        r.wheel((0.5, 0.5), (0.0, 0.001));
        r.run(500);
        assert!(r.sent.is_empty() && !r.s.active());
    }

    #[test]
    fn interruptions_lift_at_once_and_forget_the_rest() {
        for ms in [0, 8, 40, 400] {
            let mut r = Rig::new();
            for _ in 0..8 {
                r.wheel((0.5, 0.4), (0.0, -NOTCH));
            }
            r.run(ms);
            r.cancel();
            assert!(!r.s.active());
            let c = r.contacts();
            let last = c.last().unwrap();
            assert!((last[0].1 - last[last.len() - 1].1).abs() >= MIN_TRAVEL, "not a tap ({ms} ms)");
            let n = r.sent.len();
            r.run(500);
            r.cancel();
            assert_eq!(r.sent.len(), n, "nothing comes after");
        }
    }

    #[test]
    fn a_stall_skips_the_moves_it_covered() {
        let mut r = Rig::new();
        r.wheel((0.5, 0.8), (0.0, -3.0 * NOTCH));
        r.run(16);
        let n = r.sent.len();
        r.now += 300_000;
        r.tick();
        assert_eq!(r.sent.len(), n + 1, "one move for the whole stall");
        r.run(400);
        assert!(close(r.moved().1, -3.0 * NOTCH));
    }

    #[test]
    fn a_free_spinning_wheel_is_bounded() {
        let mut r = Rig::new();
        for _ in 0..500 {
            r.wheel((0.5, 0.5), (0.0, -NOTCH));
        }
        r.run(6000);
        assert!(!r.s.active(), "done within seconds");
        assert!(r.moved().1 >= -MAX_AHEAD - 0.01);
        let fastest = r.contacts().iter().flat_map(|c| c.windows(2).map(|w| (w[1].1 - w[0].1).abs()).collect::<Vec<_>>()).fold(0.0, f64::max);
        assert!(fastest <= MAX_SPEED * TICK_US as f64 / 1e6 + 1e-9);
    }
}
