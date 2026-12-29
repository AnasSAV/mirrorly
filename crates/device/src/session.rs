//! Connection lifecycle: a dedicated network thread that connects over USB,
//! streams, executes input, and reconnects when anything drops, unless the
//! user disconnected (then it waits until asked to connect again).

use std::{
    sync::{Arc, Mutex},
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
    let (kf, stats) = (keyframes.clone(), hid_stats.clone());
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
        rt.block_on(session_loop(sink, on_event, opts, chans, kf, stats));
    })?;
    Ok(DeviceHandle { hid_tx, clip_tx, want, target, keyframes, hid_stats, _thread: thread })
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
) {
    let on_event = |e: DeviceEvent| events(e);
    let hid_rx = chans.hid_rx.clone();
    let mut want = chans.want.clone();
    let mut sink = sink;
    loop {
        // Disconnected by the user: wait to be asked again.
        if !*want.borrow_and_update() {
            on_event(DeviceEvent::Disconnected(USER_DISCONNECT.into()));
            while !*want.borrow_and_update() {
                if want.changed().await.is_err() {
                    return;
                }
            }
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
    let prepared = tokio::select! {
        r = prepare(on_event, opts, target.as_deref()) => r,
        _ = turned_off(chans.want.clone()) => return (sink, USER_DISCONNECT.into()),
    };
    let Prepared { mut tunnel, media: m, fb, info } = match prepared {
        Ok(Ok(p)) => p,
        Ok(Err(reason)) => return (sink, reason),
        Err(e) => return (sink, format!("{e:#}")),
    };
    *keyframes.0.lock().unwrap() = Some(fb.clone());

    // The sink moves into the receive task for the session and comes back
    // when that task ends.
    sink.session_started(&info, keyframes.clone());
    let (cancel_tx, cancel_rx) = oneshot::channel();
    let mut rx_task = tokio::spawn(rx_loop(sink, m.video.clone(), fb.clone(), opts.now_us, cancel_rx));

    let hid = connect_hid(&mut tunnel, opts.hid_settle).await;
    let (sink, reason) = match hid {
        Err(e) => {
            let _ = cancel_tx.send(());
            match rx_task.await {
                Ok((s, _)) => (s, format!("{e:#}")),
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
            let mut hid_task = tokio::spawn(async move {
                let mut rx = rx_q.lock().await;
                // Drop anything queued before input was possible.
                while rx.try_recv().is_ok() {}
                hid::run(uhs, indigo, &mut rx, now_us, stats2, touch_path).await
            });
            // Clipboard file transfer, on its own connection to the phone.
            let clip_task = {
                let ev = events.clone();
                let bridge = clipboard::Bridge::new(
                    tunnel.adapter.clone(),
                    tunnel.handshake.clone(),
                    chans.hid_tx.clone(),
                    now_us,
                    move |c| ev(DeviceEvent::Clipboard(c)),
                );
                let q = chans.clip_rx.clone();
                tokio::spawn(async move {
                    let mut rx = q.lock().await;
                    while rx.try_recv().is_ok() {}
                    bridge.run(&mut rx).await
                })
            };
            let on_wifi = info.transport == Transport::Wifi;
            on_event(DeviceEvent::Connected(info));
            let ended = tokio::select! {
                r = &mut rx_task => {
                    hid_task.abort();
                    r.expect("receive task panicked")
                }
                // The user disconnected: stop streaming, let go of the phone.
                _ = turned_off(chans.want.clone()) => {
                    hid_task.abort();
                    let _ = cancel_tx.send(());
                    let (s, _) = rx_task.await.expect("receive task panicked");
                    (s, USER_DISCONNECT.into())
                }
                // USB is preferred: leave Wi-Fi as soon as a cable appears.
                _ = usb_appears(target.as_deref()), if on_wifi => {
                    hid_task.abort();
                    let _ = cancel_tx.send(());
                    let (s, _) = rx_task.await.expect("receive task panicked");
                    (s, "USB connected; switching to USB".into())
                }
                r = &mut hid_task => {
                    let _ = cancel_tx.send(());
                    let (s, _) = rx_task.await.expect("receive task panicked");
                    let reason = match r {
                        Ok(Err(e)) => format!("input channel failed: {e:#}"),
                        _ => "input task ended".into(),
                    };
                    (s, reason)
                }
            };
            clip_task.abort();
            ended
        }
    };
    let mut sink = sink;
    sink.session_ended();

    let mut client = m.client;
    let _ = tokio::time::timeout(Duration::from_secs(1), client.stop_media_stream()).await;
    drop(tunnel);
    (sink, reason)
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

    let m = media::start(&mut t, 1).await?;
    let rtcp_port = m.rtcp_port.ok_or_else(|| anyhow!("device answer has no RTCP port"))?;
    let fb = feedback::spawn(m.video.clone(), rtcp_port, m.our_ssrc, opts.rctl, true);
    tracing::info!("media stream up in {:.0} ms", m.start_ms);
    Ok(Ok(Prepared { tunnel: t, media: m, fb, info }))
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
}

impl Settle {
    const SLOT_US: u64 = 100_000;
    /// In one second: well above a full picture (up to 1.8 Mbit) on top of a
    /// calm animated Home Screen (1.4 Mbit), so a refresh can't cause another.
    const BUSY_BITS: u64 = 3_500_000;
    /// In half a second: above that calm Home Screen (0.7 Mbit).
    const CALM_BITS: u64 = 1_000_000;
    const MIN_GAP_US: u64 = 5_000_000;

    fn new(now: u64) -> Self {
        Self { slots: [0; 10], slot: now / Self::SLOT_US, was_busy: false, asked_us: None }
    }

    /// Count a packet; true when a full picture should be asked for now.
    fn on_packet(&mut self, now: u64, len: usize) -> bool {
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
            let rested = self.asked_us.is_none_or(|t| now.saturating_sub(t) >= Self::MIN_GAP_US);
            if self.was_busy && rested && recent <= Self::CALM_BITS {
                self.was_busy = false;
                self.asked_us = Some(now);
                ask = true;
            }
        }
        self.slots[(slot % 10) as usize] += len as u64 * 8;
        if self.slots.iter().sum::<u64>() >= Self::BUSY_BITS {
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
        use std::sync::atomic::Ordering::Relaxed;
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
    mut sink: S,
    video: Arc<UdpSocketHandle>,
    fb: Feedback,
    now_us: fn() -> u64,
    mut cancel: oneshot::Receiver<()>,
) -> (S, String) {
    use std::sync::atomic::Ordering::Relaxed;
    let mut pkts_in_frame = 0u32;
    let mut rate = RateLog::new(now_us());
    let mut settle = Settle::new(now_us());
    loop {
        let dg = tokio::select! {
            _ = &mut cancel => return (sink, "stopped".into()),
            r = tokio::time::timeout(Duration::from_secs(5), video.recv()) => match r {
                Err(_) => return (sink, "no video for 5 s (is the phone locked?)".into()),
                Ok(Err(e)) => return (sink, format!("video socket closed: {e}")),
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
        if settle.on_packet(rx, dg.data.len()) {
            tracing::info!("video: the screen settled after heavy movement; asking for a full picture");
            fb.request_keyframe();
        }
        if p.marker {
            fb.frame_ack(p.timestamp);
            fb.rx_state.frames.fetch_add(1, Relaxed);
            fb.rx_state.last_frame_pkts.store(pkts_in_frame, Relaxed);
            pkts_in_frame = 0;
        }
        if sink.rtp(p.sequence_number, p.timestamp, p.marker, p.payload, rx) {
            fb.request_keyframe();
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
    use super::Settle;

    /// Feed `secs` of 60 fps video at `mbit`; returns how often it asked.
    fn feed(s: &mut Settle, now: &mut u64, secs: f64, mbit: f64) -> u32 {
        let len = (mbit * 1e6 / 8.0 / 60.0) as usize;
        (0..(secs * 60.0) as u32)
            .filter(|_| {
                *now += 16_667;
                s.on_packet(*now, len)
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
            assert!(!s.on_packet(now + 1, 215_000));
            assert_eq!(feed(&mut s, &mut now, 20.0, calm), 0);
        }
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
        assert!(s.on_packet(now, 500));
    }
}
