//! Which way the device's screen is turned, from SpringBoard.
//!
//! Neither device sends its orientation with the picture: an iPad's
//! landscape stream stays 2272x1504 as the iPad turns, and only the content
//! turns inside it (iPhones' portrait streams likewise). SpringBoard's
//! `getInterfaceOrientation` does follow it: measured on an iPad mini 6,
//! iPadOS 27.2.1, 2026-12-05, every turn reported, ~3 ms a poll (p50; max
//! 138 ms over 234 polls). Polled here while connected, reported on change.
//!
//! It is reached through the session's tunnel (RSD
//! `com.apple.springboardservices.shim.remote`, listed by `s1_tunnel --all`),
//! so the same path serves USB and Wi-Fi.

use std::time::Duration;

use idevice::{
    RsdService,
    rsd::RsdHandshake,
    springboardservices::{InterfaceOrientation, SpringBoardServicesClient},
    tcp::handle::AdapterHandle,
};
use input::geom::Rotation;

/// How often to ask. A turn shows within this (the device's own rotation
/// animation takes about as long).
pub const POLL: Duration = Duration::from_millis(300);

/// Which way the device's interface is turned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Orientation {
    Portrait,
    PortraitUpsideDown,
    /// Turned so the top of the device points left (the "home button on
    /// the right" landscape).
    LandscapeRight,
    /// Turned so the top of the device points right.
    LandscapeLeft,
}

impl Orientation {
    fn from_springboard(o: InterfaceOrientation) -> Option<Self> {
        match o {
            InterfaceOrientation::Portrait => Some(Self::Portrait),
            InterfaceOrientation::PortraitUpsideDown => Some(Self::PortraitUpsideDown),
            InterfaceOrientation::LandscapeRight => Some(Self::LandscapeRight),
            InterfaceOrientation::LandscapeLeft => Some(Self::LandscapeLeft),
            InterfaceOrientation::Unknown => None,
        }
    }

    /// The upright interface as the panel turned clockwise (as
    /// [`Rotation::picture_to_panel`] means it): what touches on an upright
    /// view must be mapped through. Landscape with the top pointing left
    /// puts the panel's top edge on the view's left: 270°, the landscape
    /// turn verified on an iPad on 2026-10-19.
    pub fn panel_turn(self) -> Rotation {
        match self {
            Self::Portrait => Rotation::R0,
            Self::LandscapeLeft => Rotation::R90,
            Self::PortraitUpsideDown => Rotation::R180,
            Self::LandscapeRight => Rotation::R270,
        }
    }
}

/// Poll SpringBoard until the task is dropped, calling `on_change` with
/// each new orientation (the first one too). Gives up quietly if the
/// service can't be reached or fails: the view can still be turned by hand.
pub async fn watch(mut adapter: AdapterHandle, mut handshake: RsdHandshake, on_change: impl Fn(Orientation)) {
    let mut sb = match SpringBoardServicesClient::connect_rsd(&mut adapter, &mut handshake).await {
        Ok(sb) => sb,
        Err(e) => {
            tracing::warn!("orientation: no SpringBoard service ({e}); turn the view by hand");
            return;
        }
    };
    let mut last = None;
    let mut interval = tokio::time::interval(POLL);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        interval.tick().await;
        let o = match sb.get_interface_orientation().await {
            Ok(o) => o,
            Err(e) => {
                tracing::warn!("orientation: SpringBoard stopped answering ({e}); turn the view by hand");
                return;
            }
        };
        // Unknown (e.g. while locking) changes nothing.
        if let Some(o) = Orientation::from_springboard(o)
            && last != Some(o)
        {
            tracing::info!("device orientation: {o:?}");
            last = Some(o);
            on_change(o);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turns_are_a_quarter_apart() {
        // Turning the device a quarter turn turns the interface a quarter
        // turn relative to the panel; opposite orientations are half a turn.
        use Orientation::*;
        assert_eq!(Portrait.panel_turn().then(Rotation::R180), PortraitUpsideDown.panel_turn());
        assert_eq!(LandscapeLeft.panel_turn().then(Rotation::R180), LandscapeRight.panel_turn());
        assert!(LandscapeLeft.panel_turn().sideways() && LandscapeRight.panel_turn().sideways());
        assert_eq!(Orientation::from_springboard(InterfaceOrientation::Unknown), None);
    }
}
