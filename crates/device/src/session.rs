//! Connection lifecycle: a dedicated network thread that connects over USB,
//! streams, executes input, and reconnects when anything drops, unless the
//! user disconnected (then it waits until asked to connect again).

use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicBool, Ordering::Relaxed},
    },
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use idevice::{
    IdeviceService, RsdService,
    core_device::{RtpPacket, is_rtcp},
    lockdown::LockdownClient,
    provider::IdeviceProvider,
    tcp::handle::UdpSocketHandle,
};
use input::HidEvent;
use tokio::sync::{mpsc, oneshot, watch};

use crate::{
    clipboard::{self, ClipCmd, ClipEvent},
    conn::{NoDelayUsbmux, SEVERAL_ON_USB, open_tunnel, usb_device_for},
    ddi,
    feedback::{self, Feedback, RctlMode},
    hid::{self, HidStats, Indigo, Stamped, Uhs},
    media, wifi,
};

const DISPLAY_SERVICE: &str = "com.apple.coredevice.displayservice";
const VIDEO_PT: u8 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transport {
    Usb,
    Wifi,
}

#[derive(Debug, Clone)]
pub struct DeviceInfo {
    pub udid: String,
    pub name: String,
    pub product_type: String,
    pub ios_version: String,
    /// Panel size in pixels (portrait), from lockdown (cached for Wi-Fi).
    pub screen_w: u32,
    pub screen_h: u32,
    pub transport: Transport,
}

#[derive(Debug, Clone)]
pub enum DeviceEvent {
    /// Human-readable progress ("Connecting…", "Installing Developer Disk Image…").
    Status(String),
    Connected(DeviceInfo),
    Disconnected(String),
    /// File transfer through the iPhone's clipboard.
    Clipboard(ClipEvent),
}

/// Start of the reason given when the device's iOS is older than 27.
pub const NEEDS_27: &str = "Mirrorly needs iOS or iPadOS 27";

/// The reason given with `Disconnected` when the user disconnected.
pub const USER_DISCONNECT: &str = "disconnected by the user";

/// Receives the video RTP stream on the network thread. Must be quick:
/// it runs inline in the receive loop.
pub trait MediaSink: Send + 'static {
    fn session_started(&mut self, info: &DeviceInfo, keyframes: KeyframeRequester);
    /// One video RTP packet. Return `true` if the stream is broken and needs
    /// a keyframe (loss, corrupt access unit).
    fn rtp(&mut self, seq: u16, ts: u32, marker: bool, payload: &[u8], rx_us: u64) -> bool;
    /// Whether the stream may be replaced by a new one right now.
    fn can_restart(&self) -> bool;
    /// The same session goes on with a new stream (new sequence numbers and
    /// timestamps, starting with a full picture).
    fn stream_restarted(&mut self);
    fn session_ended(&mut self);
}

/// Asks the current session's encoder for a keyframe; a no-op while
/// disconnected. Cheap to clone; safe from any thread.
#[derive(Clone, Default)]
pub struct KeyframeRequester(Arc<Mutex<Option<Feedback>>>);

impl KeyframeRequester {
    pub fn request(&self) {
        if let Some(fb) = self.0.lock().unwrap().as_ref() {
            fb.request_keyframe();
        }
    }
}

#[derive(Debug, Clone)]
pub struct Options {
    /// Install the Developer Disk Image automatically when it is missing.
    pub auto_install_ddi: bool,
    /// Use Wi-Fi when no USB device is attached (and create the Wi-Fi
    /// pairing during the first USB session). USB is always preferred.
    pub wifi: bool,
    pub rctl: RctlMode,
    /// Wait after the media stream starts before input is accepted (iOS's
    /// HID auth gate re-matches asynchronously; Phase 0 used 500 ms).
    pub hid_settle: Duration,
    /// Clock shared with the app, µs.
    pub now_us: fn() -> u64,
}

pub struct DeviceHandle {
    hid_tx: mpsc::UnboundedSender<Stamped>,
    clip_tx: mpsc::UnboundedSender<ClipCmd>,
    want: watch::Sender<bool>,
    target: watch::Sender<Option<String>>,
    pub keyframes: KeyframeRequester,
    pub hid_stats: Arc<HidStats>,
    idle: Arc<Idle>,
    _thread: std::thread::JoinHandle<()>,
}

impl DeviceHandle {
    /// Queue an input event; never blocks.
    pub fn send(&self, t_us: u64, ev: HidEvent) {
        let _ = self.hid_tx.send((t_us, ev));
    }

    /// Connect (and keep reconnecting), or disconnect and leave the iPhone
    /// alone until asked again. Starts connected.
    pub fn set_connected(&self, on: bool) {
        self.want.send_replace(on);
    }

    /// Connect to this iPhone (by UDID), over USB if it is plugged in, else
    /// Wi-Fi; it stays the target for reconnects. `None`: whichever iPhone is
    /// plugged in, else any known one on Wi-Fi.
    pub fn connect_to(&self, udid: Option<String>) {
        self.target.send_replace(udid);
        self.want.send_replace(true);
    }

    /// Disconnect before the program ends, so the device stops streaming.
    /// Waits for that, but never longer than `limit`.
    pub fn close(&self, limit: Duration) {
        self.set_connected(false);
        if !self.idle.wait(limit) {
            tracing::warn!("closing without waiting any longer for the device");
        }
    }

    pub fn wants_connection(&self) -> bool {
        *self.want.borrow()
    }

    /// Put PC files on the iPhone's clipboard and paste them into the open
    /// app. Ignored while disconnected.
    pub fn paste_files(&self, files: Vec<std::path::PathBuf>) {
        let _ = self.clip_tx.send(ClipCmd::Paste(files));
    }

    /// Put Windows clipboard content on the iPhone's clipboard, and paste it
    /// (V, with the user's Ctrl held as Command) if `paste`.
    pub fn push_clipboard(&self, content: clipboard::PushContent, paste: bool) {
        let _ = self.clip_tx.send(ClipCmd::Push(content, paste));
    }

    /// Ask which apps on the phone can keep documents (the answer comes as
    /// `ClipEvent::DocApps`). Ignored while disconnected.
    pub fn document_apps(&self) {
        let _ = self.clip_tx.send(ClipCmd::DocApps);
    }

    /// Open a web address in Safari on the device (the answer comes as
    /// `ClipEvent::UrlOpened`). Ignored while disconnected.
    pub fn open_url(&self, url: String) {
        let _ = self.clip_tx.send(ClipCmd::OpenUrl(url));
    }

    /// A cloneable sender for other threads (e.g. a latency probe).
    pub fn sender(&self) -> InputSender {
        InputSender(self.hid_tx.clone())
    }
}

#[derive(Clone)]
pub struct InputSender(mpsc::UnboundedSender<Stamped>);

impl InputSender {
    pub fn send(&self, t_us: u64, ev: HidEvent) {
        let _ = self.0.send((t_us, ev));
    }
}

pub fn start<S: MediaSink>(
    sink: S,
    on_event: impl Fn(DeviceEvent) + Send + Sync + 'static,
    opts: Options,
) -> Result<DeviceHandle> {
    let (hid_tx, hid_rx) = mpsc::unbounded_channel();
    let (clip_tx, clip_rx) = mpsc::unbounded_channel();
    let (want, want_rx) = watch::channel(true);
    let (target, target_rx) = watch::channel(None);
    let keyframes = KeyframeRequester::default();
    let hid_stats = Arc::new(HidStats::default());
    let idle = Arc::new(Idle::default());
    let (kf, stats, idle2) = (keyframes.clone(), hid_stats.clone(), idle.clone());
    let on_event: Events = Arc::new(on_event);
    let chans = Channels {
        hid_rx: Arc::new(tokio::sync::Mutex::new(hid_rx)),
        hid_tx: hid_tx.clone(),
        clip_rx: Arc::new(tokio::sync::Mutex::new(clip_rx)),
        want: want_rx,
        target: target_rx,
    };
    let thread = std::thread::Builder::new().name("network".into()).spawn(move || {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("network-rt")
            .enable_all()
            .build()
            .expect("tokio runtime");
        rt.block_on(session_loop(sink, on_event, opts, chans, kf, stats, idle2));
    })?;
    Ok(DeviceHandle { hid_tx, clip_tx, want, target, keyframes, hid_stats, idle, _thread: thread })
}

/// Whether the network thread has let go of the device, for `close`.
#[derive(Default)]
struct Idle(Mutex<bool>, Condvar);

impl Idle {
    fn set(&self, idle: bool) {
        *self.0.lock().unwrap() = idle;
        self.1.notify_all();
    }

    /// False if it isn't idle within `limit`.
    fn wait(&self, limit: Duration) -> bool {
        *self.1.wait_timeout_while(self.0.lock().unwrap(), limit, |idle| !*idle).unwrap().0
    }
}

type Events = Arc<dyn Fn(DeviceEvent) + Send + Sync>;

/// Queues from the window into the network thread, kept across sessions.
struct Channels {
    hid_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<Stamped>>>,
    /// For work on the network thread that types on the phone (paste).
    hid_tx: mpsc::UnboundedSender<Stamped>,
    clip_rx: Arc<tokio::sync::Mutex<mpsc::UnboundedReceiver<ClipCmd>>>,
    /// Whether the user wants the iPhone connected.
    want: watch::Receiver<bool>,
    /// The iPhone the user chose, if any.
    target: watch::Receiver<Option<String>>,
}

/// The panel in points.
fn points(info: &DeviceInfo) -> (f64, f64) {
    // iPads and the narrower iPhones have two pixels to a point.
    let two = info.product_type.starts_with("iPad") || info.screen_w.min(info.screen_h) < 1000;
    let scale = if two { 2.0 } else { 3.0 };
    (info.screen_w as f64 / scale, info.screen_h as f64 / scale)
}

/// Resolves when the user turns the connection off.
async fn turned_off(mut want: watch::Receiver<bool>) {
    while *want.borrow_and_update() {
        if want.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

async fn session_loop<S: MediaSink>(
    sink: S,
    events: Events,
    opts: Options,
    chans: Channels,
    keyframes: KeyframeRequester,
    stats: Arc<HidStats>,
    idle: Arc<Idle>,
) {
    let on_event = |e: DeviceEvent| events(e);
    let hid_rx = chans.hid_rx.clone();
    let mut want = chans.want.clone();
    let mut sink = sink;
    loop {
        // Disconnected by the user: wait to be asked again.
        if !*want.borrow_and_update() {
            on_event(DeviceEvent::Disconnected(USER_DISCONNECT.into()));
            idle.set(true);
            while !*want.borrow_and_update() {
                if want.changed().await.is_err() {
                    return;
                }
            }
            idle.set(false);
        }
        on_event(DeviceEvent::Status("Connecting…".into()));
        let (s, reason) = run_once(sink, &on_event, &events, &opts, &chans, &keyframes, &stats).await;
        sink = s;
        *keyframes.0.lock().unwrap() = None;
        // Input typed while disconnected must not replay on reconnect.
        while hid_rx.lock().await.try_recv().is_ok() {}
        while chans.clip_rx.lock().await.try_recv().is_ok() {}
        if !*want.borrow() {
            tracing::info!("disconnected by the user");
            continue;
        }
        tracing::warn!("session ended: {reason}");
        on_event(DeviceEvent::Disconnected(reason));
        // Retry in a second, unless the user disconnects meanwhile.
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            _ = turned_off(want.clone()) => {}
        }
    }
}

/// Everything a streaming session needs before video and input start.
struct Prepared {
    tunnel: crate::conn::Tunnel,
    media: media::MediaSession,
    fb: Feedback,
    info: DeviceInfo,
}

/// One connection, start to finish. The sink always comes back, with the
/// reason the session ended.
async fn run_once<S: MediaSink>(
    mut sink: S,
    on_event: &impl Fn(DeviceEvent),
    events: &Events,
    opts: &Options,
    chans: &Channels,
    keyframes: &KeyframeRequester,
    stats: &Arc<HidStats>,
) -> (S, String) {
    // Connecting can take seconds (Wi-Fi search): give up at once if the
    // user disconnects meanwhile.
    let target = chans.target.borrow().clone();
    let starting = AtomicBool::new(false);
    let work = prepare(on_event, opts, target.as_deref(), &starting);
    tokio::pin!(work);
    let prepared = tokio::select! {
        r = &mut work => r,
        _ = turned_off(chans.want.clone()) => {
            // The device may be starting the stream right now: see that
            // through, or it would go on without us.
            if starting.load(Relaxed)
                && let Ok(Ok(Ok(mut p))) = tokio::time::timeout(Duration::from_secs(1), work).await
            {
                media::stop(&mut p.media.client).await;
            }
            return (sink, USER_DISCONNECT.into());
        }
    };
    let Prepared { mut tunnel, media: mut m, mut fb, info } = match prepared {
        Ok(Ok(p)) => p,
        Ok(Err(reason)) => return (sink, reason),
        Err(e) => return (sink, format!("{e:#}")),
    };
    *keyframes.0.lock().unwrap() = Some(fb.clone());

    // The sink moves into the receive task for the session and comes back
    // when that task ends.
    sink.session_started(&info, keyframes.clone());
    let mut rx = Rx { sink, throttle: Throttle::new((opts.now_us)()), stats: stats.clone() };
    // Clipboard file transfer, on its own connection to the phone; it goes
    // on while the stream is replaced.
    let mut clip_task: Option<tokio::task::JoinHandle<()>> = None;
    let mut first = true;
    // Once per stream: usually one, more when the device throttles it.
    let (rx, reason) = loop {
        let (cancel_tx, cancel_rx) = oneshot::channel();
        let mut rx_task = tokio::spawn(rx_loop(rx, m.video.clone(), fb.clone(), opts.now_us, cancel_rx));

        let hid = tokio::select! {
            r = connect_hid(&mut tunnel, opts.hid_settle) => r,
            _ = turned_off(chans.want.clone()) => Err(anyhow!(USER_DISCONNECT)),
        };
        let (mut back, end) = match hid {
            Err(e) => {
                let _ = cancel_tx.send(());
                match rx_task.await {
                    Ok((s, _)) => (s, End::Over(format!("{e:#}"))),
                    Err(_) => panic!("receive task panicked"),
                }
            }
            Ok((uhs, indigo)) => {
                let (rx_q, stats2, now_us) = (chans.hid_rx.clone(), stats.clone(), opts.now_us);
                // Over Wi-Fi, iOS ignores universalhidservice touch reports but
                // accepts Indigo digitizer events (measured 2026-10-18: a tap on
                // Settings did nothing via UHS, opened it via Indigo; drags work).
                // USB keeps the UHS path verified in Phases 0-1.
                let touch_path = match std::env::var("MIRROR_TOUCH").as_deref() {
                    Ok("indigo") => hid::TouchPath::Indigo,
                    Ok("uhs") => hid::TouchPath::Uhs,
                    _ if info.transport == Transport::Wifi => hid::TouchPath::Indigo,
                    _ => hid::TouchPath::Uhs,
                };
                tracing::info!("touch path: {touch_path:?}");
                let panel = points(&info);
                let mut hid_task = tokio::spawn(async move {
                    let mut rx = rx_q.lock().await;
                    // Drop anything queued before input was possible.
                    while rx.try_recv().is_ok() {}
                    hid::run(uhs, indigo, &mut rx, now_us, stats2, touch_path, panel).await
                });
                if clip_task.is_none() {
                    let ev = events.clone();
                    let bridge = clipboard::Bridge::new(
                        tunnel.adapter.clone(),
                        tunnel.handshake.clone(),
                        chans.hid_tx.clone(),
                        now_us,
                        move |c| ev(DeviceEvent::Clipboard(c)),
                    );
                    let q = chans.clip_rx.clone();
                    clip_task = Some(tokio::spawn(async move {
                        let mut rx = q.lock().await;
                        while rx.try_recv().is_ok() {}
                        bridge.run(&mut rx).await;
                    }));
                }
                let on_wifi = info.transport == Transport::Wifi;
                if std::mem::take(&mut first) {
                    on_event(DeviceEvent::Connected(info.clone()));
                }
                tokio::select! {
                    r = &mut rx_task => {
                        hid_task.abort();
                        r.expect("receive task panicked")
                    }
                    // The user disconnected: stop streaming, let go of the phone.
                    _ = turned_off(chans.want.clone()) => {
                        let_go(stats).await;
                        hid_task.abort();
                        let _ = cancel_tx.send(());
                        let (s, _) = rx_task.await.expect("receive task panicked");
                        (s, End::Over(USER_DISCONNECT.into()))
                    }
                    // USB is preferred: leave Wi-Fi as soon as a cable appears.
                    _ = usb_appears(target.as_deref()), if on_wifi => {
                        hid_task.abort();
                        let _ = cancel_tx.send(());
                        let (s, _) = rx_task.await.expect("receive task panicked");
                        (s, End::Over("USB connected; switching to USB".into()))
                    }
                    r = &mut hid_task => {
                        let _ = cancel_tx.send(());
                        let (s, _) = rx_task.await.expect("receive task panicked");
                        let reason = match r {
                            Ok(Err(e)) => format!("input channel failed: {e:#}"),
                            _ => "input task ended".into(),
                        };
                        (s, End::Over(reason))
                    }
                }
            }
        };
        match end {
            End::Over(reason) => break (back, reason),
            End::Throttled => {
                let t = (opts.now_us)();
                media::stop(&mut m.client).await;
                let again = tokio::time::timeout(Duration::from_secs(5), start_stream(&mut tunnel, opts)).await;
                match again {
                    Ok(Ok((m2, fb2))) => (m, fb) = (m2, fb2),
                    Ok(Err(e)) => break (back, format!("restarting the video: {e:#}")),
                    Err(_) => break (back, "restarting the video timed out".into()),
                }
                *keyframes.0.lock().unwrap() = Some(fb.clone());
                back.sink.stream_restarted();
                tracing::info!("video: new stream after {} ms", ((opts.now_us)() - t) / 1000);
                rx = back;
            }
        }
    };
    if let Some(t) = clip_task {
        t.abort();
    }
    let mut sink = rx.sink;
    sink.session_ended();

    media::stop(&mut m.client).await;
    drop(tunnel);
    (sink, reason)
}

/// Give releases already queued (a finger, a key) a moment to go out, so
/// nothing stays pressed on the device.
async fn let_go(stats: &HidStats) {
    for _ in 0..10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if !stats.held.load(Relaxed) {
            return;
        }
    }
}

/// Resolves once the iPhone (the chosen one, or any) is plugged in.
async fn usb_appears(target: Option<&str>) {
    loop {
        tokio::time::sleep(Duration::from_secs(2)).await;
        if usb_device_for(target).await.is_ok() {
            return;
        }
    }
}

async fn connect_hid(t: &mut crate::conn::Tunnel, settle: Duration) -> Result<(Uhs, Indigo)> {
    // iOS needs a moment before the HID surfaces accept injected input.
    tokio::time::sleep(settle).await;
    let uhs = Uhs::connect_rsd(&mut t.adapter, &mut t.handshake).await.context("hid.universalhidservice")?;
    let indigo = Indigo::connect_rsd(&mut t.adapter, &mut t.handshake).await.context("hid.indigo")?;
    Ok((uhs, indigo))
}

/// Connect, check prerequisites and start the media stream. `Ok(Err(..))`
/// is a planned early end (e.g. the DDI was just installed).
async fn prepare(
    on_event: &impl Fn(DeviceEvent),
    opts: &Options,
    target: Option<&str>,
    starting: &AtomicBool,
) -> Result<Result<Prepared, String>> {
    let (mut t, info) = match usb_device_for(target).await {
        Ok(dev) => {
            let provider = NoDelayUsbmux::new(&dev);
            let info = match read_info(&provider, &dev.udid).await {
                // The device forgot this PC (or never trusted it): ask it to
                // trust us again, then carry on.
                Err(e) if needs_pairing(&e) => {
                    // Mirrorly's own record may be the stale one (Apple's
                    // tools re-paired since): try Apple's record first.
                    let retried = if crate::pairing::forget_own_record(&dev.udid) {
                        read_info(&provider, &dev.udid).await.ok()
                    } else {
                        None
                    };
                    match retried {
                        Some(info) => info,
                        None => {
                            tracing::warn!("{e:#}: asking the device to trust this PC again");
                            crate::pairing::repair(&provider, &dev.udid, |class| {
                                on_event(DeviceEvent::Status(format!("Waiting for Trust on the {class}…")))
                            })
                            .await?;
                            read_info(&provider, &dev.udid).await?
                        }
                    }
                }
                r => r?,
            };
            if opts.wifi {
                if let Err(e) = wifi::save_info(&info) {
                    tracing::warn!("could not cache device info for Wi-Fi: {e:#}");
                }
                if !wifi::has_record(&dev.udid) {
                    on_event(DeviceEvent::Status("Setting up Wi-Fi (one time)…".into()));
                    // Own task: a panic in third-party pairing code must not
                    // take the network thread (and reconnects) down with it.
                    let (p, udid) = (provider.clone(), dev.udid.clone());
                    match tokio::spawn(async move { wifi::pair_over_usb(&p, &udid).await }).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => tracing::warn!("Wi-Fi pairing failed (USB still works): {e:#}"),
                        Err(e) => tracing::warn!("Wi-Fi pairing crashed (USB still works): {e}"),
                    }
                }
            }
            (open_tunnel(&provider).await?, info)
        }
        // Several iPhones on USB: the user has to pick one.
        Err(e) if e.to_string().contains(SEVERAL_ON_USB) => return Err(e),
        Err(usb_err) if opts.wifi => {
            let mut paired = wifi::load_paired().await;
            if let Some(udid) = target {
                paired.retain(|p| p.info.udid == udid);
            }
            if paired.is_empty() {
                return Err(usb_err.context("no Wi-Fi pairing yet: connect the iPhone by USB once"));
            }
            on_event(DeviceEvent::Status("Looking for the iPhone on Wi-Fi…".into()));
            let found = {
                let snapshot: Vec<wifi::Paired> = std::mem::take(&mut paired);
                let (found, snapshot) = tokio::task::spawn_blocking(move || {
                    let r = wifi::discover(&snapshot, Duration::from_secs(4));
                    (r, snapshot)
                })
                .await?;
                paired = snapshot;
                found?
            };
            let Some((ip, port, idx)) = found else {
                bail!(
                    "no iPhone on USB, and none found on Wi-Fi (same network? phone unlocked? Windows network set to Private?)"
                );
            };
            on_event(DeviceEvent::Status(format!("Connecting over Wi-Fi ({ip})…")));
            let p = paired.swap_remove(idx);
            let info = p.info;
            let mut record = p.record;
            let tunnel = tokio::spawn(async move { wifi::open_tunnel(ip, port, &mut record).await })
                .await
                .map_err(|e| anyhow!("Wi-Fi tunnel setup crashed: {e}"))??;
            (tunnel, info)
        }
        Err(usb_err) => return Err(usb_err),
    };
    for (stage, ms) in &t.timings {
        tracing::info!("{:?} tunnel: {stage} {ms:.0} ms", info.transport);
    }
    // Apple's remote screen and control service needs iOS/iPadOS 27: older
    // devices refuse it ("Remote control requires iOS 27.0 or later on this
    // device", CoreDevice 9021, seen on iPadOS 26.1).
    // Only judged on fresh details (USB): over Wi-Fi the version is the one
    // remembered from the last USB connection, possibly before an update;
    // there the device's own refusal is shown instead.
    let major = info.ios_version.split('.').next().and_then(|m| m.parse::<u32>().ok());
    if info.transport == Transport::Usb && major.is_some_and(|m| m < 27) {
        let class = if info.product_type.starts_with("iPad") { "iPad" } else { "iPhone" };
        let os = if class == "iPad" { "iPadOS" } else { "iOS" };
        bail!("{NEEDS_27}: this {class} has {os} {}", info.ios_version);
    }
    if !t.handshake.services.contains_key(DISPLAY_SERVICE) {
        if ddi::installed(&mut t).await?.is_some() {
            bail!("the phone offers no display service even with the Developer Disk Image installed");
        }
        if !opts.auto_install_ddi {
            bail!("Developer Disk Image not installed (run with --install-ddi)");
        }
        on_event(DeviceEvent::Status("Installing the Developer Disk Image…".into()));
        ddi::install(&mut t).await.context("installing the Developer Disk Image")?;
        // The RSD service list is fixed at handshake time: reconnect.
        return Ok(Err("Developer Disk Image installed; reconnecting".into()));
    }

    starting.store(true, Relaxed);
    let (m, fb) = start_stream(&mut t, opts).await?;
    Ok(Ok(Prepared { tunnel: t, media: m, fb, info }))
}

async fn start_stream(t: &mut crate::conn::Tunnel, opts: &Options) -> Result<(media::MediaSession, Feedback)> {
    let m = media::start(t, 1).await?;
    let rtcp_port = m.rtcp_port.ok_or_else(|| anyhow!("device answer has no RTCP port"))?;
    let fb = feedback::spawn(m.video.clone(), rtcp_port, m.our_ssrc, opts.rctl, true);
    tracing::info!("media stream up in {:.0} ms", m.start_ms);
    Ok((m, fb))
}

/// What the receive task holds for a session, handed from stream to stream.
struct Rx<S> {
    sink: S,
    throttle: Throttle,
    stats: Arc<HidStats>,
}

/// Why the receive task ended.
enum End {
    Over(String),
    /// The device cut its bitrate and stays there: start a new stream.
    Throttled,
}

/// What to do about a stream that may be throttled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Nothing,
    /// Looks throttled: ask for a full picture and see how big it is.
    AskPicture,
    /// It is throttled.
    Restart,
}

/// Notices a stream the device has throttled: many frames a second with next
/// to nothing in them (seen: 5 Mbit/s to 0.3, for minutes, until a new
/// stream). A calm screen can look the same, so two full pictures in a row
/// settle it: a throttled encoder sent 13-25 KB, a healthy one nearly always
/// 47-270 KB. A restart that doesn't bring the rate back makes the next one
/// wait twice as long.
struct Throttle {
    second_us: u64,
    bits: u64,
    frames: u32,
    /// Bytes of the current frame, and of the largest one this second.
    frame_bytes: u64,
    largest: u64,
    /// Seconds in a row that looked throttled.
    low: u32,
    had_traffic: bool,
    asked: bool,
    /// Full pictures in a row that were small.
    small: u32,
    /// No new question before this, unless there is real traffic first.
    ask_after_us: u64,
    restarted_us: Option<u64>,
    wait_us: u64,
}

impl Throttle {
    /// Low enough for a 24 fps film; a still screen has 22 fps.
    const FPS: u32 = 20;
    /// Seen throttled with up to 0.8 Mbit in a second.
    const LOW_BITS: u64 = 900_000;
    const TRAFFIC_BITS: u64 = 2_500_000;
    const LOW_SECONDS: u32 = 4;
    const SMALL_PICTURE: u64 = 35_000;
    const SMALL_PICTURES: u32 = 2;
    const ASK_AGAIN_US: u64 = 60_000_000;
    const MIN_WAIT_US: u64 = 60_000_000;
    const MAX_WAIT_US: u64 = 600_000_000;
    /// The first full picture is over; what follows shows the real rate.
    const JUDGE_FROM_US: u64 = 2_000_000;
    const JUDGE_UNTIL_US: u64 = 10_000_000;
    const RECOVERED_BITS: u64 = 1_000_000;

    fn new(now: u64) -> Self {
        Self {
            second_us: now,
            bits: 0,
            frames: 0,
            frame_bytes: 0,
            largest: 0,
            low: 0,
            had_traffic: false,
            asked: false,
            small: 0,
            ask_after_us: 0,
            restarted_us: None,
            wait_us: Self::MIN_WAIT_US,
        }
    }

    /// Count a packet. `Restart` repeats every second until `restarting`, so
    /// the caller can wait for a good moment.
    fn on_packet(&mut self, now: u64, len: usize, end_of_frame: bool) -> Check {
        self.bits += len as u64 * 8;
        self.frame_bytes += len as u64;
        if end_of_frame {
            self.frames += 1;
            self.largest = self.largest.max(self.frame_bytes);
            self.frame_bytes = 0;
        }
        let us = now.saturating_sub(self.second_us);
        if us < 1_000_000 {
            return Check::Nothing;
        }
        // A longer gap (no video for a while) is not a throttled second.
        let whole = us < 1_500_000;
        let (bits, frames, largest) = (self.bits, self.frames, self.largest);
        (self.second_us, self.bits, self.frames, self.largest) = (now, 0, 0, 0);
        if let Some(t) = self.restarted_us {
            let age = now.saturating_sub(t);
            if (Self::JUDGE_FROM_US + 1_000_000..Self::JUDGE_UNTIL_US).contains(&age) && bits >= Self::RECOVERED_BITS {
                self.wait_us = Self::MIN_WAIT_US;
            }
        }
        if bits >= Self::TRAFFIC_BITS {
            self.had_traffic = true;
            self.ask_after_us = 0;
        }
        if std::mem::take(&mut self.asked) {
            // The answer to last second's question.
            // The rate must still be low, apart from that picture.
            if whole && largest <= Self::SMALL_PICTURE && bits.saturating_sub(largest * 8) <= Self::LOW_BITS {
                self.small += 1;
            } else {
                self.low = 0;
                self.small = 0;
                self.ask_after_us = now + Self::ASK_AGAIN_US;
            }
        } else if whole && frames >= Self::FPS && bits <= Self::LOW_BITS {
            self.low += 1;
        } else {
            self.low = 0;
            self.small = 0;
        }
        let rested = self.restarted_us.is_none_or(|t| now.saturating_sub(t) >= self.wait_us);
        if !rested {
            Check::Nothing
        } else if self.small >= Self::SMALL_PICTURES {
            Check::Restart
        } else if self.had_traffic && self.low >= Self::LOW_SECONDS && now >= self.ask_after_us {
            self.asked = true;
            Check::AskPicture
        } else {
            Check::Nothing
        }
    }

    fn restarting(&mut self, now: u64) {
        // Doubled in advance; set back when the new stream does better.
        if self.restarted_us.is_some() {
            self.wait_us = (self.wait_us * 2).min(Self::MAX_WAIT_US);
        }
        *self = Self { restarted_us: Some(now), wait_us: self.wait_us, ..Self::new(now) };
    }
}

/// Notices when the screen settles after heavy movement. While much of the
/// screen moves, the device's bitrate cap (6 Mbit/s) makes the picture coarse,
/// and once it is still the encoder sends only tiny updates: the smears stay
/// (seen on an iPad: 0.5 Mbit/s, no loss, picture still damaged). One full
/// picture at that moment clears them.
struct Settle {
    /// Bits received in each of the last ten 100 ms slots.
    slots: [u64; 10],
    slot: u64,
    was_busy: bool,
    asked_us: Option<u64>,
    /// The shortest time to the next question.
    gap_us: u64,
}

impl Settle {
    const SLOT_US: u64 = 100_000;
    /// In one second: well above a full picture (up to 1.8 Mbit) on top of a
    /// calm animated Home Screen (1.4 Mbit), so a refresh can't cause another.
    const BUSY_BITS: u64 = 3_500_000;
    /// In half a second: above that calm Home Screen (0.7 Mbit).
    const CALM_BITS: u64 = 1_000_000;
    const MIN_GAP_US: u64 = 5_000_000;
    /// Questions that follow each other without the user touching anything
    /// wait twice as long each time, up to this.
    const MAX_GAP_US: u64 = 60_000_000;
    /// The full picture is not movement, nor is what refines it: an iPad sent
    /// 6-8 Mbit more until 2.5 s after the question. Counting that, it asked
    /// every five seconds for ever.
    const OWN_US: u64 = 4_000_000;

    fn new(now: u64) -> Self {
        Self { slots: [0; 10], slot: now / Self::SLOT_US, was_busy: false, asked_us: None, gap_us: Self::MIN_GAP_US }
    }

    /// Count a packet; true when a full picture should be asked for now.
    /// `last_input`: when the user last touched something.
    fn on_packet(&mut self, now: u64, len: usize, last_input: u64) -> bool {
        let slot = now / Self::SLOT_US;
        let mut ask = false;
        if slot > self.slot {
            // The half second before this slot is complete.
            let gone = slot - self.slot;
            for s in 1..=gone.min(10) {
                self.slots[((self.slot + s) % 10) as usize] = 0;
            }
            self.slot = slot;
            let recent: u64 = (1..=5).map(|b| self.slots[((slot + 10 - b) % 10) as usize]).sum();
            if self.asked_us.is_some_and(|t| last_input > t) {
                self.gap_us = Self::MIN_GAP_US;
            }
            let since = self.asked_us.map(|t| now.saturating_sub(t));
            let rested = since.is_none_or(|s| s >= self.gap_us);
            if self.was_busy && rested && recent <= Self::CALM_BITS {
                self.was_busy = false;
                let again = since.is_some_and(|s| s < 2 * self.gap_us) && self.asked_us.is_some_and(|t| last_input <= t);
                self.gap_us = if again { (self.gap_us * 2).min(Self::MAX_GAP_US) } else { Self::MIN_GAP_US };
                self.asked_us = Some(now);
                ask = true;
            }
        }
        self.slots[(slot % 10) as usize] += len as u64 * 8;
        let own = self.asked_us.is_some_and(|t| now.saturating_sub(t) < Self::OWN_US);
        if !own && self.slots.iter().sum::<u64>() >= Self::BUSY_BITS {
            self.was_busy = true;
        }
        ask
    }
}

/// What the video really uses: one log line every few seconds.
struct RateLog {
    since_us: u64,
    bytes: u64,
    frames: u32,
    frame_bytes: u64,
    largest_frame: u64,
    /// Bytes in the current second, and the busiest second so far.
    second: (u64, u64),
    busiest: u64,
    first_frame: bool,
}

impl RateLog {
    const EVERY_US: u64 = 5_000_000;

    fn new(now: u64) -> Self {
        Self { since_us: now, bytes: 0, frames: 0, frame_bytes: 0, largest_frame: 0, second: (now, 0), busiest: 0, first_frame: true }
    }

    fn on_packet(&mut self, now: u64, len: usize, end_of_frame: bool, fb: &Feedback) {
            let st = &fb.rx_state;
        let len = len as u64;
        self.bytes += len;
        self.frame_bytes += len;
        if now.saturating_sub(self.second.0) >= 1_000_000 {
            self.second = (now, 0);
        }
        self.second.1 += len;
        self.busiest = self.busiest.max(self.second.1);
        if end_of_frame {
            self.frames += 1;
            self.largest_frame = self.largest_frame.max(self.frame_bytes);
            if std::mem::take(&mut self.first_frame) {
                tracing::info!("video: first frame {} KB", self.frame_bytes / 1000);
            }
            self.frame_bytes = 0;
        }
        let us = now.saturating_sub(self.since_us);
        if us >= Self::EVERY_US {
            let expected = st.highest_ext_seq.load(Relaxed).wrapping_sub(st.base_seq.load(Relaxed)) as u64 + 1;
            let missing = expected.saturating_sub(st.packets.load(Relaxed));
            tracing::info!(
                "video: {:.2} Mbit/s, busiest second {:.2} Mbit/s, {:.1} fps, largest frame {} KB, {missing} packets missing and {} full pictures asked for this session",
                self.bytes as f64 * 8.0 / us as f64,
                self.busiest as f64 * 8.0 / 1e6,
                self.frames as f64 * 1e6 / us as f64,
                self.largest_frame / 1000,
                fb.keyframe_requests.load(Relaxed),
            );
            *self = Self { first_frame: false, ..Self::new(now) };
        }
    }
}

async fn rx_loop<S: MediaSink>(
    mut st: Rx<S>,
    video: Arc<UdpSocketHandle>,
    fb: Feedback,
    now_us: fn() -> u64,
    mut cancel: oneshot::Receiver<()>,
) -> (Rx<S>, End) {
    let mut pkts_in_frame = 0u32;
    let mut rate = RateLog::new(now_us());
    let mut settle = Settle::new(now_us());
    loop {
        let dg = tokio::select! {
            _ = &mut cancel => return (st, End::Over("stopped".into())),
            r = tokio::time::timeout(Duration::from_secs(5), video.recv()) => match r {
                Err(_) => return (st, End::Over("no video for 5 s (is the phone locked?)".into())),
                Ok(Err(e)) => return (st, End::Over(format!("video socket closed: {e}"))),
                Ok(Ok(dg)) => dg,
            },
        };
        let rx = now_us();
        if is_rtcp(&dg.data) {
            continue;
        }
        let Some(p) = RtpPacket::parse(&dg.data) else { continue };
        if p.payload_type != VIDEO_PT {
            continue;
        }
        fb.rx_state.on_packet(p.ssrc, p.sequence_number, p.timestamp);
        pkts_in_frame += 1;
        rate.on_packet(rx, dg.data.len(), p.marker, &fb);
        if settle.on_packet(rx, dg.data.len(), st.stats.last_input_us.load(Relaxed)) {
            tracing::info!("video: the screen settled after heavy movement; asking for a full picture");
            fb.request_keyframe();
        }
        if p.marker {
            fb.frame_ack(p.timestamp);
            fb.rx_state.frames.fetch_add(1, Relaxed);
            fb.rx_state.last_frame_pkts.store(pkts_in_frame, Relaxed);
            pkts_in_frame = 0;
        }
        if st.sink.rtp(p.sequence_number, p.timestamp, p.marker, p.payload, rx) {
            fb.request_keyframe();
        }
        let check = st.throttle.on_packet(rx, dg.data.len(), p.marker);
        if check == Check::AskPicture {
            fb.request_keyframe();
        }
        // Never under the user's finger: input needs a running stream.
        if check == Check::Restart
            && !st.stats.held.load(Relaxed)
            && rx.saturating_sub(st.stats.last_input_us.load(Relaxed)) >= 1_000_000
            && st.sink.can_restart()
        {
            st.throttle.restarting(rx);
            tracing::warn!("video: the device throttled the stream; starting a new one");
            return (st, End::Throttled);
        }
    }
}

/// The device doesn't know this PC (InvalidHostID), this PC has no record
/// for it, or the records don't match (the session's TLS handshake fails:
/// the device was paired again elsewhere).
fn needs_pairing(e: &anyhow::Error) -> bool {
    e.chain().any(|c| {
        matches!(c.downcast_ref::<idevice::IdeviceError>(), Some(idevice::IdeviceError::InvalidHostID))
            || c.to_string().starts_with("no pairing record")
            || c.to_string().contains("tls handshake")
    })
}

async fn read_info(provider: &NoDelayUsbmux, udid: &str) -> Result<DeviceInfo> {
    let pairing = provider.get_pairing_file().await.context("no pairing record: unlock the phone and tap Trust")?;
    let mut lockdown = LockdownClient::connect(provider).await?;
    lockdown.start_session(&pairing).await.context("lockdown session (is the phone trusted?)")?;
    let s = |v: Result<plist::Value, idevice::IdeviceError>| match v {
        Ok(plist::Value::String(s)) => s,
        _ => String::new(),
    };
    let name = s(lockdown.get_value(Some("DeviceName"), None).await);
    let product_type = s(lockdown.get_value(Some("ProductType"), None).await);
    let ios_version = s(lockdown.get_value(Some("ProductVersion"), None).await);
    let int = |v: Result<plist::Value, idevice::IdeviceError>| match v {
        Ok(plist::Value::Integer(i)) => i.as_unsigned().map(|u| u as u32),
        _ => None,
    };
    let screen_w = int(lockdown.get_value(Some("ScreenWidth"), Some("com.apple.mobile.iTunes")).await);
    let screen_h = int(lockdown.get_value(Some("ScreenHeight"), Some("com.apple.mobile.iTunes")).await);
    let dev_mode = lockdown
        .get_value(Some("DeveloperModeStatus"), Some("com.apple.security.mac.amfi"))
        .await;
    if matches!(dev_mode, Ok(plist::Value::Boolean(false))) {
        // The switch is hidden in Settings until a developer tool asks iOS to
        // show it. This changes no setting; the user still turns it on.
        if let Ok(mut amfi) = idevice::amfi::AmfiClient::connect(provider).await {
            let _ = amfi.reveal_developer_mode_option_in_ui().await;
        }
        bail!("Developer Mode is off: Settings > Privacy & Security > Developer Mode");
    }
    let (screen_w, screen_h) = match (screen_w, screen_h) {
        (Some(w), Some(h)) => (w, h),
        _ => bail!("lockdown did not report the screen size"),
    };
    Ok(DeviceInfo { udid: udid.to_string(), name, product_type, ios_version, screen_w, screen_h, transport: Transport::Usb })
}

#[cfg(test)]
mod tests {
    use super::{Check, DeviceInfo, Idle, Settle, Throttle, Transport, points};
    use std::{sync::Arc, time::Duration};

    #[test]
    fn panel_in_points() {
        let device = |product_type: &str, screen_w, screen_h| DeviceInfo {
            udid: String::new(),
            name: String::new(),
            product_type: product_type.into(),
            ios_version: String::new(),
            screen_w,
            screen_h,
            transport: Transport::Usb,
        };
        assert_eq!(points(&device("iPad14,6", 2048, 2732)), (1024.0, 1366.0));
        assert_eq!(points(&device("iPhone12,1", 828, 1792)), (414.0, 896.0));
        assert_eq!(points(&device("iPhone15,2", 1179, 2556)), (393.0, 852.0));
    }

    #[test]
    fn closing_waits_for_the_device_but_not_forever() {
        let ms = Duration::from_millis;
        let idle = Arc::new(Idle::default());
        let t = std::time::Instant::now();
        assert!(!idle.wait(ms(50)), "still busy: gives up");
        assert!(t.elapsed() < ms(1000));
        let other = idle.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(ms(30));
            other.set(true);
        });
        let t = std::time::Instant::now();
        assert!(idle.wait(ms(5000)));
        assert!(t.elapsed() < ms(2000), "returns as soon as it is idle");
        thread.join().unwrap();
        assert!(idle.wait(ms(0)));
    }

    /// One second of video per `(Mbit/s, fps)`. Full pictures come back
    /// `picture` bytes large. Returns the questions, and the seconds of the
    /// restarts.
    fn play(t: &mut Throttle, now: &mut u64, video: &[(f64, u32)], picture: usize) -> (u32, Vec<usize>) {
        let (mut asked, mut restarts, mut full) = (0, Vec::new(), false);
        for (sec, &(mbit, fps)) in video.iter().enumerate() {
            for _ in 0..fps {
                *now += 1_000_000 / fps as u64;
                let len = if std::mem::take(&mut full) { picture } else { (mbit * 1e6 / 8.0 / fps as f64) as usize };
                match t.on_packet(*now, len, true) {
                    Check::Nothing => {}
                    Check::AskPicture => {
                        asked += 1;
                        full = true;
                    }
                    Check::Restart => {
                        restarts.push(sec);
                        t.restarting(*now);
                    }
                }
            }
        }
        (asked, restarts)
    }

    const THROTTLED: usize = 17_000;
    const HEALTHY: usize = 140_000;

    /// Three recorded streams that were throttled, from a few seconds before.
    #[test]
    fn recorded_throttling_is_caught() {
        let fps60 = [(5.4, 60), (5.0, 60), (5.1, 60), (4.6, 60), (1.4, 60), (0.2, 60), (0.2, 60), (0.2, 60), (0.2, 59), (0.4, 60), (0.33, 60), (0.35, 60)];
        let fps35 = [(5.47, 34), (5.39, 36), (4.03, 34), (0.68, 36), (0.57, 34), (0.54, 36), (0.69, 34), (0.45, 36), (0.39, 34), (0.32, 36)];
        let fps28 = [(5.18, 29), (5.21, 28), (4.05, 29), (0.34, 27), (0.39, 26), (0.3, 30), (0.35, 25), (0.34, 27), (0.3, 26), (0.33, 28)];
        for (video, cut) in [(&fps60[..], 5), (&fps35, 3), (&fps28, 3)] {
            let mut now = 5_000_000;
            let mut t = Throttle::new(now);
            let (_, restarts) = play(&mut t, &mut now, video, THROTTLED);
            assert_eq!(restarts.len(), 1, "{video:?}");
            assert!(restarts[0] - cut <= 6, "{restarts:?}");
        }
    }

    #[test]
    fn throttled_film_is_restarted_each_time() {
        let mut now = 5_000_000;
        let mut t = Throttle::new(now);
        for _ in 0..3 {
            assert_eq!(play(&mut t, &mut now, &[(5.2, 24); 70], HEALTHY), (0, vec![]), "healthy");
            assert_eq!(play(&mut t, &mut now, &[(0.3, 24); 8], THROTTLED).1.len(), 1);
        }
        play(&mut t, &mut now, &[(5.2, 24); 10], HEALTHY);
        assert_eq!(t.wait_us, Throttle::MIN_WAIT_US);
    }

    #[test]
    fn calm_screens_are_left_alone() {
        // After real traffic: a still screen, a small animation, a quiet film.
        for calm in [(0.05, 22), (0.4, 60), (0.7, 24)] {
            let mut now = 0;
            let mut t = Throttle::new(now);
            play(&mut t, &mut now, &[(5.0, 60); 5], HEALTHY);
            let (asked, restarts) = play(&mut t, &mut now, &[calm; 600], HEALTHY);
            assert!(restarts.is_empty(), "{calm:?}");
            assert!((1..=10).contains(&asked), "about one question a minute: {asked}");
        }
        // Enough data (a Home Screen that wiggles), or none before: no question.
        let mut now = 0;
        let mut t = Throttle::new(now);
        assert_eq!(play(&mut t, &mut now, &[(0.4, 60); 60], HEALTHY).0, 0);
        play(&mut t, &mut now, &[(5.0, 60); 5], HEALTHY);
        assert_eq!(play(&mut t, &mut now, &[(1.3, 40); 60], HEALTHY).0, 0);
    }

    #[test]
    fn throttling_after_a_calm_screen_is_caught() {
        let mut now = 0;
        let mut t = Throttle::new(now);
        play(&mut t, &mut now, &[(5.0, 60); 5], HEALTHY);
        play(&mut t, &mut now, &[(0.05, 22); 8], HEALTHY);
        play(&mut t, &mut now, &[(5.0, 24); 5], HEALTHY);
        assert_eq!(play(&mut t, &mut now, &[(0.3, 24); 8], THROTTLED).1.len(), 1);
    }

    #[test]
    fn one_small_picture_is_not_enough() {
        let mut now = 0;
        let mut t = Throttle::new(now);
        play(&mut t, &mut now, &[(5.0, 60); 5], HEALTHY);
        // Low for a while, a small answer, and real video again.
        let video = [(0.3, 48), (0.3, 48), (0.3, 48), (0.3, 48), (0.3, 48), (0.3, 48), (4.0, 48), (4.0, 48)];
        assert_eq!(play(&mut t, &mut now, &video, THROTTLED), (2, vec![]));
    }

    #[test]
    fn at_most_one_restart_a_minute() {
        let mut now = 0;
        let mut t = Throttle::new(now);
        let mut all = Vec::new();
        for _ in 0..20 {
            let from = now;
            play(&mut t, &mut now, &[(5.0, 60); 4], HEALTHY);
            let (_, r) = play(&mut t, &mut now, &[(0.3, 60); 26], THROTTLED);
            all.extend(r.iter().map(|s| from / 1_000_000 + 4 + *s as u64));
        }
        assert!(all.len() > 1 && all.windows(2).all(|w| w[1] - w[0] >= 60), "{all:?}");
    }

    #[test]
    fn useless_restarts_wait_longer_each_time() {
        let mut now = 0;
        let mut t = Throttle::new(now);
        let mut waits = Vec::new();
        for _ in 0..4 {
            t.had_traffic = true;
            let from = now;
            while play(&mut t, &mut now, &[(0.3, 60)], THROTTLED).1.is_empty() {}
            waits.push((now - from) / 1_000_000);
        }
        assert!(waits.windows(2).skip(1).all(|w| w[1] > w[0]), "{waits:?}");
    }

    /// Feed `secs` of 60 fps video at `mbit`; returns how often it asked.
    fn feed(s: &mut Settle, now: &mut u64, secs: f64, mbit: f64) -> u32 {
        let len = (mbit * 1e6 / 8.0 / 60.0) as usize;
        (0..(secs * 60.0) as u32)
            .filter(|_| {
                *now += 16_667;
                s.on_packet(*now, len, 0)
            })
            .count() as u32
    }

    #[test]
    fn asks_once_when_heavy_movement_settles() {
        for calm in [0.5, 1.4] {
            let mut now = 7_000_000;
            let mut s = Settle::new(now);
            assert_eq!(feed(&mut s, &mut now, 5.0, calm), 0, "calm from the start");
            assert_eq!(feed(&mut s, &mut now, 30.0, 5.4), 0, "not while it still moves");
            assert_eq!(feed(&mut s, &mut now, 0.9, calm), 1, "soon after it stops");
            // The full picture arrives in a burst and must not count as movement.
            assert!(!s.on_packet(now + 1, 215_000, 0));
            assert_eq!(feed(&mut s, &mut now, 20.0, calm), 0);
        }
    }

    /// A Home Screen, recorded 2026-12-29, in kbit per 100 ms: a widget
    /// changes; each full picture asked for is refined for two seconds; else
    /// 170. That asked again every five seconds.
    #[test]
    fn refining_the_full_picture_is_not_movement() {
        #[rustfmt::skip]
        const WIDGET: [usize; 19] = [
            223, 91, 175, 215, 228, 723, 506, 415, 568, 515, 510, 338, 323, 270, 166, 125, 166, 210, 85,
        ];
        #[rustfmt::skip]
        const REFINED: [usize; 30] = [
            906, 9, 9, 43, 352, 655, 277, 585, 340, 75, 700, 562, 408, 546, 153, 1144, 15, 41, 295, 147,
            173, 214, 138, 173, 222, 90, 215, 173, 220, 88,
        ];
        let mut now = 0;
        let mut s = Settle::new(now);
        let mut asked = Vec::new();
        let mut video: std::collections::VecDeque<usize> = WIDGET.into();
        for slot in 0..3000 {
            let kbit = video.pop_front().unwrap_or(170);
            for _ in 0..4 {
                now += 25_000;
                if s.on_packet(now, kbit * 1000 / 8 / 4, 0) {
                    asked.push(slot);
                    video = REFINED.into();
                }
            }
        }
        assert_eq!(asked.len(), 1, "in five minutes: {asked:?}");
    }

    /// Whatever moves on its own is asked about less and less; the user's
    /// next touch starts afresh.
    #[test]
    fn repeats_without_input_get_rarer() {
        let mut now = 0;
        let mut s = Settle::new(now);
        let mut cycles = |s: &mut Settle, n, input: bool| {
            let mut asked = 0;
            for _ in 0..n * 60 {
                // 1.5 s of movement, 1 s of rest.
                let t = now % 2_500_000;
                now += 16_667;
                let mbit = if t < 1_500_000 { 5.4 } else { 0.2 };
                asked += s.on_packet(now, (mbit * 1e6 / 8.0 / 60.0) as usize, if input { now } else { 0 }) as u32;
            }
            asked
        };
        let alone = cycles(&mut s, 300, false);
        assert!((5..=9).contains(&alone), "{alone} in five minutes");
        let used = cycles(&mut s, 60, true);
        assert!(used >= 6, "{used} in a minute of use");
    }

    /// 1.5 Mbit/s, and 2.5 Mbit in the second after each full picture: this
    /// asked every five seconds, over and over.
    #[test]
    fn its_own_picture_is_not_movement() {
        let mut now = 0;
        let mut s = Settle::new(now);
        feed(&mut s, &mut now, 5.0, 5.4);
        let mut asked = 0;
        for _ in 0..20 {
            let n = feed(&mut s, &mut now, 1.5, 1.5);
            asked += n;
            if n > 0 {
                s.on_packet(now, 116_000, 0);
                asked += feed(&mut s, &mut now, 1.0, 2.6);
            }
            asked += feed(&mut s, &mut now, 3.0, 1.5);
        }
        assert_eq!(asked, 1);
    }

    #[test]
    fn stop_and_go_does_not_flood() {
        let mut now = 0;
        let mut s = Settle::new(now);
        let asked: u32 = (0..20).map(|_| feed(&mut s, &mut now, 1.0, 5.4) + feed(&mut s, &mut now, 1.0, 0.5)).sum();
        assert!((4..=8).contains(&asked), "{asked} in 40 s");
    }

    #[test]
    fn a_gap_without_video_counts_as_calm() {
        let mut now = 0;
        let mut s = Settle::new(now);
        feed(&mut s, &mut now, 3.0, 5.4);
        now += 4_000_000;
        assert!(s.on_packet(now, 500, 0));
    }
}
