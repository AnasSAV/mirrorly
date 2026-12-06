//! usbmuxd access with TCP_NODELAY, and the CoreDeviceProxy tunnel.
//!
//! idevice's own `UsbmuxdAddr::to_socket` connects to 127.0.0.1:27015 without
//! TCP_NODELAY. Every byte we exchange with the phone (video in, HID out) rides
//! that one loopback socket, so small HID writes must not wait on Nagle.

use std::{future::Future, pin::Pin, time::Instant};

use anyhow::{Context, Result, bail};
use idevice::{
    Idevice, IdeviceError, IdeviceService,
    core_device_proxy::CoreDeviceProxy,
    pairing_file::PairingFile,
    provider::IdeviceProvider,
    rsd::RsdHandshake,
    tcp::handle::AdapterHandle,
    usbmuxd::{Connection, UsbmuxdConnection, UsbmuxdDevice},
};

pub const USBMUXD_ADDR: &str = "127.0.0.1:27015";
const LABEL: &str = "iphone-mirror";

pub async fn usbmuxd() -> Result<UsbmuxdConnection, IdeviceError> {
    let socket = tokio::net::TcpStream::connect(USBMUXD_ADDR).await?;
    // Only Apple's service may answer here (see amds). Checked once the
    // connection is made, so it is the listener this socket reached;
    // nothing has been sent yet.
    crate::amds::check_listener()?;
    // MIRROR_NAGLE=1 leaves Nagle on, only to measure what NODELAY buys.
    socket.set_nodelay(std::env::var_os("MIRROR_NAGLE").is_none())?;
    Ok(UsbmuxdConnection::new(Box::new(socket), 0))
}

/// Said when more than one iPhone is plugged in and none was chosen.
pub const SEVERAL_ON_USB: &str = "iPhones are plugged in; choose one";

/// Every USB-attached device.
pub async fn usb_devices() -> Result<Vec<UsbmuxdDevice>> {
    let mut mux = usbmuxd()
        .await
        .context("cannot reach Apple Mobile Device Service on 127.0.0.1:27015")?;
    let devices = mux.get_devices().await?.into_iter().filter(|d| d.connection_type == Connection::Usb);
    Ok(devices
        .filter(|d| {
            let ok = valid_udid(&d.udid);
            if !ok {
                tracing::warn!("ignoring a USB device with an unusual id ({} characters)", d.udid.len());
            }
            ok
        })
        .collect())
}

/// An id as iPhones and iPads report it: letters, digits and dashes. Ids
/// name Mirrorly's pairing files, so anything else (a path, "..") is refused
/// rather than used.
pub fn valid_udid(udid: &str) -> bool {
    (1..=64).contains(&udid.len()) && udid.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Said when the chosen device is mirrored in another Mirrorly window.
pub const IN_ANOTHER_WINDOW: &str = "is open in another Mirrorly window";

/// Said when the only device left is this PC's display (automatic choice
/// leaves it alone; the user can still pick it).
pub const SHOWING_DISPLAY: &str = "is this PC's display; pick it to mirror it anyway";

/// Which of the USB-attached devices (`usb`, by id) to use: the chosen one
/// (`target`), or the only one plugged in. Devices another window holds
/// (`taken`) never count; without a choice, neither does this PC's display
/// (`showing`). When several are left, the one this window already holds
/// (`held`) wins.
pub fn pick_usb<'a>(
    usb: &'a [String],
    target: Option<&str>,
    held: Option<&str>,
    taken: impl Fn(&str) -> bool,
    showing: impl Fn(&str) -> bool,
) -> Result<&'a str> {
    if let Some(udid) = target {
        let Some(d) = usb.iter().find(|d| *d == udid) else {
            bail!("no iPhone on USB: the chosen iPhone is not plugged in");
        };
        if taken(d) {
            bail!("this iPhone {IN_ANOTHER_WINDOW}");
        }
        return Ok(d);
    }
    let free: Vec<&String> = usb.iter().filter(|d| !taken(d) && !showing(d)).collect();
    match free.len() {
        0 if !usb.is_empty() => bail!("no iPhone on USB that is free to mirror"),
        0 => bail!("no iPhone on USB: plug it in, unlock it and tap Trust"),
        1 => Ok(free[0]),
        n => match free.iter().find(|d| Some(d.as_str()) == held) {
            Some(d) => Ok(d),
            None => bail!("{n} {SEVERAL_ON_USB}"),
        },
    }
}

/// The USB-attached device to use (see `pick_usb`), skipping devices other
/// Mirrorly windows hold and, unless chosen, this PC's display.
pub async fn usb_device_for(target: Option<&str>, held: Option<&str>) -> Result<UsbmuxdDevice> {
    let usb = usb_devices().await?;
    let ids: Vec<String> = usb.iter().map(|d| d.udid.clone()).collect();
    let pick = pick_usb(&ids, target, held, crate::claim::elsewhere, crate::claim::showing)?.to_string();
    Ok(usb.into_iter().find(|d| d.udid == pick).expect("picked from this list"))
}

/// The single USB-attached device, or an error explaining what is wrong.
pub async fn usb_device() -> Result<UsbmuxdDevice> {
    usb_device_for(None, None).await
}

/// `IdeviceProvider` over usbmuxd whose sockets all have TCP_NODELAY set.
#[derive(Debug, Clone)]
pub struct NoDelayUsbmux {
    pub udid: String,
    pub device_id: u32,
}

impl NoDelayUsbmux {
    pub fn new(dev: &UsbmuxdDevice) -> Self {
        Self {
            udid: dev.udid.clone(),
            device_id: dev.device_id,
        }
    }
}

impl IdeviceProvider for NoDelayUsbmux {
    fn connect(
        &self,
        port: u16,
    ) -> Pin<Box<dyn Future<Output = Result<Idevice, IdeviceError>> + Send>> {
        let device_id = self.device_id;
        Box::pin(async move {
            usbmuxd()
                .await?
                .connect_to_device(device_id, port, LABEL)
                .await
        })
    }

    fn label(&self) -> &str {
        LABEL
    }

    /// Mirrorly's own record for the device if it keeps one (made when
    /// Apple's service would not store a re-pairing), else Apple's.
    fn get_pairing_file(
        &self,
    ) -> Pin<Box<dyn Future<Output = Result<PairingFile, IdeviceError>> + Send>> {
        let udid = self.udid.clone();
        Box::pin(async move {
            if let Some(p) = crate::pairing::own_record(&udid) {
                return Ok(p);
            }
            usbmuxd().await?.get_pair_record(&udid).await
        })
    }
}

/// An open CoreDeviceProxy tunnel with the userspace TCP/UDP stack running and
/// the RSD service list fetched.
pub struct Tunnel {
    pub adapter: AdapterHandle,
    pub handshake: RsdHandshake,
    pub host_ip: String,
    pub device_ip: String,
    pub mtu: u16,
    /// (stage, milliseconds) for the setup sequence.
    pub timings: Vec<(&'static str, f64)>,
}

pub async fn open_tunnel(provider: &NoDelayUsbmux) -> Result<Tunnel> {
    let mut timings = Vec::new();
    let t = Instant::now();
    let proxy = CoreDeviceProxy::connect(provider)
        .await
        .context("CoreDeviceProxy failed (needs Trust, Developer Mode, unlocked)")?;
    timings.push(("lockdown + CoreDeviceProxy handshake", ms(t)));
    let info = proxy.tunnel_info().clone();

    let t = Instant::now();
    let mut adapter = proxy.create_software_tunnel()?.to_async_handle();
    let rsd = adapter
        .connect(info.server_rsd_port)
        .await
        .context("TCP connect to RSD over the tunnel")?;
    timings.push(("userspace TCP connect to RSD", ms(t)));

    let t = Instant::now();
    let handshake = RsdHandshake::new(rsd).await.context("RSD handshake")?;
    timings.push(("RSD handshake", ms(t)));

    Ok(Tunnel {
        host_ip: adapter.host_ip().to_string(),
        device_ip: adapter.peer_ip().to_string(),
        adapter,
        handshake,
        mtu: info.mtu,
        timings,
    })
}

pub fn ms(since: Instant) -> f64 {
    since.elapsed().as_secs_f64() * 1000.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_plain_device_ids_are_used() {
        assert!(valid_udid("00008030-001A35E22EF8802E"));
        assert!(valid_udid("4f1c2a0b9e8d7c6b5a4f3e2d1c0b9a8f7e6d5c4b"));
        let long = "a".repeat(65);
        for bad in ["", "..\\..\\canary", "C:\\Temp\\x", "\\\\host\\share\\x", "a/b", "id.plist", &long] {
            assert!(!valid_udid(bad), "{bad}");
        }
    }

    fn ids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    fn no(_: &str) -> bool {
        false
    }

    #[test]
    fn picks_the_only_free_device() {
        assert_eq!(pick_usb(&ids(&["a"]), None, None, no, no).unwrap(), "a");
        // The other is in another window: this one is the only choice.
        assert_eq!(pick_usb(&ids(&["a", "b"]), None, None, |d| d == "a", no).unwrap(), "b");
        let e = pick_usb(&ids(&["a", "b"]), None, None, no, no).unwrap_err().to_string();
        assert!(e.contains(SEVERAL_ON_USB), "{e}");
        // Several, but this window already has one of them.
        assert_eq!(pick_usb(&ids(&["a", "b"]), None, Some("b"), no, no).unwrap(), "b");
    }

    #[test]
    fn nothing_free_is_not_a_choice() {
        let e = pick_usb(&ids(&[]), None, None, no, no).unwrap_err().to_string();
        assert!(e.contains("no iPhone on USB"), "{e}");
        let e = pick_usb(&ids(&["a"]), None, None, |_| true, no).unwrap_err().to_string();
        assert!(e.contains("no iPhone on USB"), "falls back to Wi-Fi: {e}");
        assert!(!e.contains(IN_ANOTHER_WINDOW), "{e}");
    }

    #[test]
    fn the_display_is_left_alone_unless_chosen() {
        let ipad = |d: &str| d == "ipad";
        assert_eq!(pick_usb(&ids(&["ipad", "phone"]), None, None, no, ipad).unwrap(), "phone", "not a choice between two");
        let e = pick_usb(&ids(&["ipad"]), None, None, no, ipad).unwrap_err().to_string();
        assert!(e.contains("no iPhone on USB"), "{e}");
        assert_eq!(pick_usb(&ids(&["ipad"]), Some("ipad"), None, no, ipad).unwrap(), "ipad", "the user picked it");
    }

    #[test]
    fn the_chosen_device() {
        assert_eq!(pick_usb(&ids(&["a", "b"]), Some("b"), None, no, no).unwrap(), "b");
        let e = pick_usb(&ids(&["a"]), Some("b"), None, no, no).unwrap_err().to_string();
        assert!(e.contains("not plugged in"), "{e}");
        let e = pick_usb(&ids(&["a", "b"]), Some("b"), None, |d| d == "b", no).unwrap_err().to_string();
        assert!(e.contains(IN_ANOTHER_WINDOW), "{e}");
    }
}
