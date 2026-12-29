//! Executes [`HidEvent`]s on the phone's HID services.
//!
//! Runs as its own task so input never waits behind video work. Sends are
//! fire-and-forget XPC messages (Phase 0: ~0.1 ms each). Anything with a
//! duration (button holds, the App Switcher swipe) is put on a deadline
//! scheduler instead of sleeping, so live input keeps flowing meanwhile.

use std::{
    cmp::Reverse,
    collections::BinaryHeap,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::Result;
use idevice::{
    ReadWrite,
    core_device::{
        ButtonState, DigitizerEdge, DigitizerEventType, DigitizerTarget, IndigoHidClient,
        TOUCHSCREEN_STATE_CONTACT, TOUCHSCREEN_STATE_RELEASE, UniversalHidServiceClient,
    },
};
use input::{
    EdgePhase, HidEvent, Side,
    geom::to_u16,
    scroll::{self, Finger, Scroller},
};
use tokio::{sync::mpsc, time::Instant};

pub type Uhs = UniversalHidServiceClient<Box<dyn ReadWrite>>;
pub type Indigo = IndigoHidClient<Box<dyn ReadWrite>>;

/// An input event and when the window received it (µs on the app epoch).
pub type Stamped = (u64, HidEvent);

#[derive(Debug, Default)]
pub struct HidStats {
    pub sent: AtomicU64,
    pub coalesced: AtomicU64,
    /// Last window-event -> send-start delay, µs.
    pub last_queue_us: AtomicU64,
    /// A finger, button or key is down, or a scripted gesture is running.
    pub held: AtomicBool,
    /// When input last went to the device, µs.
    pub last_input_us: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Op {
    Touch { contact: bool, x: u16, y: u16 },
    /// Indigo digitizer event: bottom-edge gestures, and touches on the
    /// Indigo path (`edge = None`).
    Edge { phase: DigitizerEventType, x: f64, y: f64, edge: DigitizerEdge },
    Button { page: u64, usage: u64, down: bool },
    Key { usage: u16, down: bool },
}

/// Scheduler entry; ordered by due time, then insertion order.
#[derive(Debug, PartialEq)]
struct Due(Instant, u64, Op);
impl Eq for Due {}
impl PartialOrd for Due {
    fn partial_cmp(&self, o: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(o))
    }
}
impl Ord for Due {
    fn cmp(&self, o: &Self) -> std::cmp::Ordering {
        (self.0, self.1).cmp(&(o.0, o.1))
    }
}

/// Which service carries ordinary touches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPath {
    /// 58-byte touchscreen reports on `universalhidservice` (verified over USB).
    Uhs,
    /// `IndigoDigitizerEvent` with `edge = none` on `hid.indigo`.
    Indigo,
}

/// `size`: the panel in points.
pub(crate) async fn run(
    mut uhs: Uhs,
    mut indigo: Indigo,
    rx: &mut mpsc::UnboundedReceiver<Stamped>,
    now_us: fn() -> u64,
    stats: Arc<HidStats>,
    touch_path: TouchPath,
    size: (f64, f64),
) -> Result<()> {
    let mut indigo_touch_down = false;
    let mut sched: BinaryHeap<Reverse<Due>> = BinaryHeap::new();
    let mut seq = 0u64;
    let mut batch = Vec::new();
    let mut touching = false;
    let mut edge = false;
    let mut keys: Vec<u16> = Vec::new();
    stats.held.store(false, Relaxed);
    let mut scroller = Scroller::new(size);
    let mut fingers = Vec::new();
    let mut scroll_at = Instant::now();
    loop {
        let next = sched.peek().map(|Reverse(d)| d.0);
        tokio::select! {
            biased;
            first = rx.recv() => {
                let Some(first) = first else { return Ok(()) };
                batch.clear();
                batch.push(first);
                while let Ok(e) = rx.try_recv() {
                    batch.push(e);
                }
                for i in 0..batch.len() {
                    let (t, ev) = batch[i];
                    if superseded(touching, &ev, batch.get(i + 1).map(|b| &b.1)) {
                        stats.coalesced.fetch_add(1, Relaxed);
                        continue;
                    }
                    match ev {
                        HidEvent::Touch { .. } => touching = true,
                        HidEvent::Release { .. } => touching = false,
                        HidEvent::Edge { phase, .. } => edge = phase != EdgePhase::End,
                        HidEvent::Key { usage, down } => {
                            keys.retain(|k| *k != usage);
                            if down {
                                keys.push(usage);
                            }
                        }
                        _ => {}
                    }
                    stats.last_queue_us.store(now_us().saturating_sub(t), Relaxed);
                    stats.last_input_us.store(now_us(), Relaxed);
                    match ev {
                        // Not under a finger that is already down.
                        HidEvent::Scroll { x, y, dx, dy } if !touching && !edge => {
                            let at = (x as f64 / 65535.0, y as f64 / 65535.0);
                            scroller.wheel(now_us(), at, (dx, dy));
                            scroll_at = Instant::now();
                        }
                        // Letting go of a key (Shift, for sideways) is fine.
                        HidEvent::Scroll { .. } | HidEvent::Key { down: false, .. } => {}
                        _ => scroller.cancel(now_us(), &mut fingers),
                    }
                    send_fingers(&mut uhs, &mut indigo, &mut fingers, touch_path, &mut indigo_touch_down, &stats).await?;
                    let now = Instant::now();
                    for (delay, op) in expand(ev) {
                        let op = route_touch(op, touch_path, &mut indigo_touch_down);
                        if delay.is_zero() {
                            exec(&mut uhs, &mut indigo, op).await?;
                            stats.sent.fetch_add(1, Relaxed);
                        } else {
                            seq += 1;
                            sched.push(Reverse(Due(now + delay, seq, op)));
                        }
                    }
                }
            }
            _ = tokio::time::sleep_until(next.unwrap_or_else(Instant::now)), if next.is_some() => {
                let now = Instant::now();
                while sched.peek().is_some_and(|Reverse(d)| d.0 <= now) {
                    let Reverse(Due(_, _, op)) = sched.pop().unwrap();
                    exec(&mut uhs, &mut indigo, op).await?;
                    stats.sent.fetch_add(1, Relaxed);
                    stats.last_input_us.store(now_us(), Relaxed);
                }
            }
            _ = tokio::time::sleep_until(scroll_at), if scroller.active() => {
                // From now, not from when this was due: after a stall the
                // finger goes straight to where it should be.
                scroller.tick(now_us(), &mut fingers);
                scroll_at = Instant::now() + Duration::from_micros(scroll::TICK_US);
                send_fingers(&mut uhs, &mut indigo, &mut fingers, touch_path, &mut indigo_touch_down, &stats).await?;
                stats.last_input_us.store(now_us(), Relaxed);
            }
        }
        if let Some(b) = scroller.take_finished() {
            tracing::info!(
                "scrolled: {} wheel steps, {:.2} screens, {} ms, finger put back {} times",
                b.steps,
                b.distance,
                b.us / 1000,
                b.replaced
            );
        }
        stats.held.store(touching || edge || scroller.active() || !keys.is_empty() || !sched.is_empty(), Relaxed);
    }
}

/// Send what the scroller wants, in order.
async fn send_fingers(
    uhs: &mut Uhs,
    indigo: &mut Indigo,
    fingers: &mut Vec<Finger>,
    path: TouchPath,
    down: &mut bool,
    stats: &HidStats,
) -> Result<()> {
    for f in fingers.drain(..) {
        exec(uhs, indigo, route_touch(finger_op(f), path, down)).await?;
        stats.sent.fetch_add(1, Relaxed);
    }
    Ok(())
}

fn finger_op(f: Finger) -> Op {
    let (contact, (x, y)) = match f {
        Finger::At(x, y) => (true, (x, y)),
        Finger::Up(x, y) => (false, (x, y)),
    };
    Op::Touch { contact, x: to_u16(x), y: to_u16(y) }
}

/// On the Indigo path, turn touchscreen samples into digitizer events:
/// first contact = Start, later contacts = Position, release = End.
fn route_touch(op: Op, path: TouchPath, down: &mut bool) -> Op {
    let Op::Touch { contact, x, y } = op else { return op };
    if path == TouchPath::Uhs {
        return op;
    }
    let phase = match (contact, *down) {
        (true, false) => DigitizerEventType::Start,
        (true, true) => DigitizerEventType::Position,
        (false, _) => DigitizerEventType::End,
    };
    *down = contact;
    Op::Edge { phase, x: x as f64 / 65535.0, y: y as f64 / 65535.0, edge: DigitizerEdge::None }
}

/// A move is dropped only when a newer sample of the same contact is already
/// queued right behind it (coalesce under backlog, never otherwise). A Touch
/// is a move only while a contact is already down (`touching`); the
/// touch-down sample itself is never dropped.
fn superseded(touching: bool, ev: &HidEvent, next: Option<&HidEvent>) -> bool {
    match (ev, next) {
        (HidEvent::Touch { .. }, Some(HidEvent::Touch { .. })) => touching,
        (
            HidEvent::Edge { phase: EdgePhase::Move, .. },
            Some(HidEvent::Edge { phase: EdgePhase::Move | EdgePhase::End, .. }),
        ) => true,
        _ => false,
    }
}

/// Turn one event into wire ops, each with a delay from now.
fn expand(ev: HidEvent) -> Vec<(Duration, Op)> {
    let now = Duration::ZERO;
    match ev {
        HidEvent::Touch { x, y } => vec![(now, Op::Touch { contact: true, x, y })],
        HidEvent::Release { x, y } => vec![(now, Op::Touch { contact: false, x, y })],
        HidEvent::Edge { phase, x, y, side } => {
            let phase = match phase {
                EdgePhase::Start => DigitizerEventType::Start,
                EdgePhase::Move => DigitizerEventType::Position,
                EdgePhase::End => DigitizerEventType::End,
            };
            vec![(now, Op::Edge { phase, x, y, edge: digitizer_edge(side) })]
        }
        HidEvent::Key { usage, down } => vec![(now, Op::Key { usage, down })],
        HidEvent::Button { button } => {
            let (page, usage, hold) = button.usage();
            vec![
                (now, Op::Button { page, usage, down: true }),
                (Duration::from_millis(hold), Op::Button { page, usage, down: false }),
            ]
        }
        HidEvent::AppSwitcher { side, travel } => app_switcher_script(side, travel),
        // Handled by the scroller in `run`.
        HidEvent::Scroll { .. } | HidEvent::ScrollEnd => Vec::new(),
    }
}

/// Bottom-edge swipe to 30 % of the height over 400 ms, hold 800 ms,
/// release: the timing that opened the App Switcher in Phase 0 (Test C).
/// The Indigo edge flag for a panel edge: it names the panel edge the
/// swipe starts on (an iPad in landscape takes Home from its left side,
/// flagged left; 2026-10-19).
fn digitizer_edge(side: Side) -> DigitizerEdge {
    match side {
        Side::Top => DigitizerEdge::Top,
        Side::Bottom => DigitizerEdge::Bottom,
        Side::Left => DigitizerEdge::Left,
        Side::Right => DigitizerEdge::Right,
    }
}

/// Swipe in from `side` by `travel`, then hold: the App Switcher. Measured:
/// iPhone 11 upright 0.30 (to y = 0.70); iPad 10th generation in landscape
/// 0.45 (a 0.85 flick goes Home instead).
fn app_switcher_script(side: Side, travel: f64) -> Vec<(Duration, Op)> {
    const STEP_MS: u64 = 8;
    const SWIPE_MS: u64 = 400;
    const HOLD_MS: u64 = 800;
    let edge = digitizer_edge(side);
    let (x0, y0) = side.at(0.5);
    let (x1, y1) = side.inward(0.5, travel);
    let mut ops = vec![(Duration::ZERO, Op::Edge { phase: DigitizerEventType::Start, x: x0, y: y0, edge })];
    let mut t = STEP_MS;
    while t <= SWIPE_MS + HOLD_MS {
        let f = (t as f64 / SWIPE_MS as f64).min(1.0);
        let (x, y) = (x0 + (x1 - x0) * f, y0 + (y1 - y0) * f);
        ops.push((Duration::from_millis(t), Op::Edge { phase: DigitizerEventType::Position, x, y, edge }));
        t += STEP_MS;
    }
    ops.push((Duration::from_millis(t), Op::Edge { phase: DigitizerEventType::End, x: x1, y: y1, edge }));
    ops
}

async fn exec(uhs: &mut Uhs, indigo: &mut Indigo, op: Op) -> Result<()> {
    match op {
        Op::Touch { contact, x, y } => {
            let state = if contact { TOUCHSCREEN_STATE_CONTACT } else { TOUCHSCREEN_STATE_RELEASE };
            uhs.send_touchscreen(state, x, y, None).await?;
        }
        Op::Edge { phase, x, y, edge } => {
            indigo
                .send_digitizer((x, y), None, phase, edge, DigitizerTarget::MainScreen)
                .await?;
        }
        Op::Button { page, usage, down } => {
            let st = if down { ButtonState::Down } else { ButtonState::Up };
            indigo.send_button(page, usage, st).await?;
        }
        Op::Key { usage, down } => {
            let st = if down { ButtonState::Down } else { ButtonState::Up };
            indigo.send_keyboard(usage as u64, st).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use input::Button;

    #[test]
    fn moves_coalesce_only_behind_newer_samples() {
        let t = HidEvent::Touch { x: 1, y: 1 };
        let t2 = HidEvent::Touch { x: 2, y: 2 };
        let r = HidEvent::Release { x: 1, y: 1 };
        assert!(superseded(true, &t, Some(&t2)), "move behind a newer move");
        assert!(!superseded(false, &t, Some(&t2)), "touch-down is never dropped");
        assert!(!superseded(true, &t, Some(&r)), "last sample before release is kept");
        assert!(!superseded(true, &t, None));
        assert!(!superseded(true, &r, Some(&t)));
        let m = HidEvent::Edge { phase: EdgePhase::Move, x: 0.5, y: 0.9, side: Side::Bottom };
        let end = HidEvent::Edge { phase: EdgePhase::End, x: 0.5, y: 0.8, side: Side::Bottom };
        assert!(superseded(false, &m, Some(&end)));
        assert!(!superseded(false, &end, None));
    }

    #[test]
    fn button_is_down_then_up_after_hold() {
        let ops = expand(HidEvent::Button { button: Button::Home });
        assert_eq!(ops.len(), 2);
        assert_eq!(ops[0].0, Duration::ZERO);
        assert_eq!(ops[1].0, Duration::from_millis(80));
        assert!(matches!(ops[1].1, Op::Button { down: false, usage: 0x40, .. }));
    }

    #[test]
    fn app_switcher_script_shape() {
        let ops = app_switcher_script(Side::Bottom, 0.30);
        assert!(matches!(ops.first().unwrap().1, Op::Edge { phase: DigitizerEventType::Start, y, .. } if y == 1.0));
        assert!(matches!(ops.last().unwrap().1, Op::Edge { phase: DigitizerEventType::End, y, .. } if (y - 0.70).abs() < 1e-9));
        assert!(ops.last().unwrap().0 >= Duration::from_millis(1200));
        assert!(ops.windows(2).all(|w| w[0].0 <= w[1].0));
    }

    #[test]
    fn app_switcher_from_the_side_in_landscape() {
        // iPad in landscape: from the panel's left side, 0.45 in, flagged left.
        let ops = app_switcher_script(Side::Left, 0.45);
        assert!(matches!(ops.first().unwrap().1, Op::Edge { x, y, edge: DigitizerEdge::Left, .. } if x == 0.0 && y == 0.5));
        assert!(matches!(ops.last().unwrap().1, Op::Edge { x, edge: DigitizerEdge::Left, .. } if (x - 0.45).abs() < 1e-9));
    }
}
