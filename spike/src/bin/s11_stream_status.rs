//! s11: is a display stream still running on the device (one Mirrorly
//! started and never stopped)? Prints the media stream server status and,
//! with `--stop`, stops every stream, then prints the status again.
//!
//!   s11_stream_status
//!   s11_stream_status --stop

use anyhow::{Context, Result};
use clap::Parser;
use idevice::{RsdService, core_device::DisplayServiceClient};
use spike::conn::{NoDelayUsbmux, open_tunnel, usb_device};

#[derive(Parser)]
struct Args {
    /// Stop every media stream on the device.
    #[arg(long)]
    stop: bool,
}

#[tokio::main]
async fn main() -> Result<()> {
    spike::init_logging();
    let args = Args::parse();
    let dev = usb_device().await?;
    let mut t = open_tunnel(&NoDelayUsbmux::new(&dev)).await?;
    let mut client = DisplayServiceClient::connect_rsd(&mut t.adapter, &mut t.handshake)
        .await
        .context("connect com.apple.coredevice.displayservice (is the DDI installed?)")?;

    let status = client.get_media_stream_server_status().await.context("getmediastreamserverstatus")?;
    println!("== status before ==");
    print(&status);

    if args.stop {
        let r = client.stop_media_stream().await.context("stopmediastream")?;
        println!("== stopmediastream answered ==");
        print(&r);
        let status = client.get_media_stream_server_status().await.context("getmediastreamserverstatus")?;
        println!("== status after ==");
        print(&status);
    }
    Ok(())
}

fn print(v: &plist::Value) {
    let mut out = Vec::new();
    match plist::to_writer_xml(&mut out, v) {
        Ok(()) => println!("{}", String::from_utf8_lossy(&out)),
        Err(_) => println!("{v:?}"),
    }
}
