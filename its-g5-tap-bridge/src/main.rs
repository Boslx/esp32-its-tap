use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use clap::Parser;
use log::{info, warn};
use tappers::{tokio::AsyncTap, Interface};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_serial::SerialPortBuilderExt;

use etherparse::Ethernet2Header;
use libwifi::{frame::Frame, parse_frame, Addresses};

mod error;
mod serial_proto;

pub mod its_proto {
    include!(concat!(env!("OUT_DIR"), "/its.rs"));
}

/// Expected firmware version string reported by the board.
/// The bridge logs a warning if the board reports a different version.
const EXPECTED_FW_VERSION: &str = "1.1.0";

const CHANNEL_MIN: u32 = 172;
const CHANNEL_MAX: u32 = 184;
const CHANNEL_DEFAULT: u32 = 180;

fn channel_freq_mhz(channel: u32) -> u32 {
    5000 + 5 * channel
}

fn parse_channel(value: &str) -> std::result::Result<u32, String> {
    let channel: u32 = value
        .parse()
        .map_err(|_| format!("invalid channel '{value}': expected a number"))?;
    if !(CHANNEL_MIN..=CHANNEL_MAX).contains(&channel) || !channel.is_multiple_of(2) {
        return Err(format!(
            "channel {channel} invalid: expected an even ITS-G5 channel {CHANNEL_MIN}-{CHANNEL_MAX}"
        ));
    }
    Ok(channel)
}

use error::{Error, Result, Skip, SkipResult};
use its_proto::{
    from_board::Msg as FromMsg, to_board::Msg, Frame as ProtoFrame, FromBoard, ToBoard,
};
use serial_proto::{encode_to_board, FrameDecoder};

// -- CLI --------------------------------------------------------------------

#[derive(Parser, Debug)]
#[command(
    name = "its-g5-tap-bridge",
    about = "Bidirectional serial<->TAP bridge for ITS-G5"
)]
struct Cli {
    /// TAP interface name
    #[arg(long, default_value = "its-g5-tap")]
    tap: String,

    /// Serial port path
    #[arg(long, default_value = "/dev/ttyACM0")]
    serial: String,

    /// Serial baud rate
    #[arg(long, default_value = "115200")]
    baud: u32,

    /// ITS-G5 channel (even, 172-184)
    #[arg(long, default_value_t = CHANNEL_DEFAULT, value_parser = parse_channel)]
    channel: u32,

    /// Print info logs (heartbeats and every bridged frame)
    #[arg(long)]
    verbose: bool,
}

// -- 802.11 <-> Ethernet conversion -------------------------------------------

/// LLC + SNAP OUI prefix before the EtherType in an 802.11 data field.
const LLC_SNAP: [u8; 6] = [0xaa, 0xaa, 0x03, 0x00, 0x00, 0x00];

/// LLC + SNAP OUI + EtherType.
const LLC_SNAP_HEADER: usize = 8;

/// Largest 802.11 frame the firmware accepts (`MAX_PAYLOAD_SIZE`).
const MAX_WIFI_FRAME: usize = 2304;

/// Convert an 802.11 QoS Data frame to an Ethernet II frame, or say why it is skipped.
fn wifi_to_ethernet(wifi: &[u8]) -> SkipResult<Vec<u8>> {
    let frame = parse_frame(wifi, false)?;
    let Frame::QosData(qos) = &frame else {
        return Err(Skip::NotQosData);
    };
    let src_mac = qos.src().ok_or(Skip::NoSourceAddress)?.0;
    if qos.data.len() < LLC_SNAP_HEADER || !qos.data.starts_with(&LLC_SNAP) {
        return Err(Skip::NoSnapHeader);
    }

    let mut eth = Vec::with_capacity(14 + qos.data.len() - LLC_SNAP_HEADER);
    eth.extend_from_slice(&qos.dest().0); // destination
    eth.extend_from_slice(&src_mac); // source
    eth.extend_from_slice(&qos.data[6..8]); // EtherType
    eth.extend_from_slice(&qos.data[LLC_SNAP_HEADER..]); // GeoNetworking payload
    Ok(eth)
}

/// Wrap an Ethernet II frame in the fixed 802.11 QoS Data header the board expects.
fn ethernet_to_wifi(eth: &[u8]) -> SkipResult<Vec<u8>> {
    let (hdr, payload) = Ethernet2Header::from_slice(eth)?;

    let mut out = Vec::with_capacity(26 + LLC_SNAP_HEADER + payload.len());
    out.extend_from_slice(&[0x88, 0x00, 0x00, 0x00]); // QoS data, no flags, duration 0
    out.extend_from_slice(&hdr.destination);
    out.extend_from_slice(&hdr.source);
    out.extend_from_slice(&[0xff; 6]); // BSSID
    out.extend_from_slice(&[0xf0, 0x18]); // sequence control, the firmware overwrites it
    out.extend_from_slice(&[0x25, 0x00]); // QoS control
    out.extend_from_slice(&LLC_SNAP);
    out.extend_from_slice(&hdr.ether_type.0.to_be_bytes());
    out.extend_from_slice(payload);
    Ok(out)
}

// -- Helpers ----------------------------------------------------------------

/// Pretty-print a MAC address from 6 bytes.
fn fmt_mac(mac: &[u8]) -> String {
    if mac.len() < 6 {
        return "?".into();
    }
    format!(
        "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]
    )
}

// -- Bridge tasks -----------------------------------------------------------

/// Serial -> TAP: read framed protobuf from the serial port, decode
/// `FromBoard` messages, convert 802.11 -> Ethernet, and inject into TAP.
async fn serial_to_tap(
    mut port: impl AsyncReadExt + Unpin,
    tap: Arc<AsyncTap>,
    last_hb: Arc<Mutex<Option<Instant>>>,
) -> Result<()> {
    info!("Serial: listening");

    let mut decoder = FrameDecoder::new();
    let mut buf = [0u8; 2048];
    let mut mismatch_warned = false;

    loop {
        let n = port
            .read(&mut buf)
            .await
            .map_err(|e| Error::io("reading serial port", e))?;
        if n == 0 {
            continue;
        }

        // The only place where a skipped message is logged.
        for msg in decoder.push(&buf[..n])? {
            if let Err(e) = handle_message(msg, &tap, &last_hb, &mut mismatch_warned).await {
                warn!("{e}");
            }
        }
    }
}

/// Handle one message from the board. An error here skips the message only.
async fn handle_message(
    msg: FromBoard,
    tap: &AsyncTap,
    last_hb: &Mutex<Option<Instant>>,
    mismatch_warned: &mut bool,
) -> Result<()> {
    match msg.msg {
        Some(FromMsg::Heartbeat(hb)) => {
            *last_hb.lock().unwrap() = Some(Instant::now());

            if !*mismatch_warned && hb.version != EXPECTED_FW_VERSION {
                *mismatch_warned = true;
                warn!(
                    "Firmware version mismatch: board reports '{}', bridge expects '{}'",
                    hb.version, EXPECTED_FW_VERSION,
                );
            }

            info!(
                "HB [#{}] v{} ch={}  uptime={}s  heap={}K  min_heap={}K  \
                 TX={}  RX={}  dropped={}  MAC={}",
                hb.hb_seq,
                hb.version,
                hb.channel,
                hb.uptime_s,
                hb.free_heap / 1024,
                hb.min_free_heap / 1024,
                hb.tx_count,
                hb.rx_count,
                hb.rx_dropped,
                fmt_mac(&hb.src_mac),
            );
            Ok(())
        }
        Some(FromMsg::ReceivedFrame(rf)) => {
            let frame = rf.frame.ok_or(Error::DroppedMessage(Skip::NoFrameData))?;
            let eth_frame = wifi_to_ethernet(&frame.frame_data).map_err(Error::DroppedWifiFrame)?;

            info!(
                "serial->TAP: {}B 802.11 -> {}B Eth  rssi={}dBm  src={}",
                frame.frame_data.len(),
                eth_frame.len(),
                rf.rssi,
                fmt_mac(&rf.src_mac),
            );

            tap.send(&eth_frame)
                .await
                .map_err(|e| Error::io("injecting frame into TAP", e))?;
            Ok(())
        }
        None => Err(Error::DroppedMessage(Skip::EmptyMessage)),
    }
}

/// TAP -> Serial: read Ethernet frames from TAP, convert to 802.11 QoS Data,
/// wrap in `ToBoard` protobuf, frame it, and write to the serial port.
async fn tap_to_serial(mut port: impl AsyncWriteExt + Unpin, tap: Arc<AsyncTap>) -> Result<()> {
    info!("TAP->serial: ready");

    let mut buf = [0u8; 65536];

    loop {
        let n = tap
            .recv(&mut buf)
            .await
            .map_err(|e| Error::io("reading from TAP", e))?;

        // The only place where a skipped frame is logged.
        match send_frame(&mut port, &buf[..n]).await {
            Ok(wire_len) => info!("TAP->serial: {n}B Eth -> {wire_len}B 802.11"),
            Err(e) => warn!("{e}"),
        }
    }
}

/// Convert one Ethernet frame from the TAP and write it to the serial port.
async fn send_frame(port: &mut (impl AsyncWriteExt + Unpin), eth: &[u8]) -> Result<usize> {
    let wifi_frame = ethernet_to_wifi(eth).map_err(Error::DroppedEthernetFrame)?;
    if wifi_frame.len() > MAX_WIFI_FRAME {
        return Err(Error::DroppedWifiFrame(Skip::TooLarge {
            len: wifi_frame.len(),
            max: MAX_WIFI_FRAME,
        }));
    }

    let wire = encode_to_board(&ToBoard {
        msg: Some(Msg::Frame(ProtoFrame {
            frame_data: wifi_frame,
        })),
    });
    port.write_all(&wire)
        .await
        .map_err(|e| Error::io("writing serial port", e))?;
    Ok(wire.len())
}

// -- Main -------------------------------------------------------------------

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let cli = Cli::parse();

    let filter = if cli.verbose { "info" } else { "warn" };
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or(filter)).init();

    if let Err(e) = run(cli).await {
        eprintln!("Error: {e}");
        std::process::exit(1);
    }
}

async fn run(cli: Cli) -> Result<()> {
    // -- Open TAP device --
    let if_name = Interface::new(&cli.tap).map_err(|e| Error::io("creating TAP interface", e))?;
    let mut tap = AsyncTap::new_named(if_name).map_err(|e| Error::io("opening TAP device", e))?;
    tap.set_up()
        .map_err(|e| Error::io("bringing TAP interface up", e))?;
    let tap = Arc::new(tap);

    info!("TAP device '{}' is up", cli.tap);
    info!("Expecting firmware version {}", EXPECTED_FW_VERSION);

    // -- Shared heartbeat state for the watchdog --
    let last_hb = Arc::new(Mutex::new(None::<Instant>));
    let last_hb_watchdog = last_hb.clone();

    // -- Warn once per outage when no heartbeat arrives for > 3 intervals --
    tokio::spawn(async move {
        let mut warned = false;
        loop {
            tokio::time::sleep(Duration::from_secs(5)).await;
            let stale = last_hb_watchdog
                .lock()
                .unwrap()
                .is_some_and(|t| t.elapsed() > Duration::from_secs(35));
            if stale && !warned {
                warn!("No heartbeat for 35s — the ESP32 may be dead or disconnected!");
            }
            warned = stale;
        }
    });

    // -- Open the serial port and bridge both directions until either fails --
    let serial_port = tokio_serial::new(&cli.serial, cli.baud)
        .open_native_async()
        .map_err(|source| Error::SerialPort {
            port: cli.serial.clone(),
            baud: cli.baud,
            source,
        })?;
    let (serial_rx, mut serial_tx) = tokio::io::split(serial_port);
    info!("Serial: {} @ {} baud -- opened", cli.serial, cli.baud);

    info!(
        "Channel: {} ({} MHz)",
        cli.channel,
        channel_freq_mhz(cli.channel)
    );

    let set_channel = ToBoard {
        msg: Some(Msg::SetChannel(cli.channel)),
    };
    serial_tx
        .write_all(&encode_to_board(&set_channel))
        .await
        .map_err(|e| Error::io("writing serial port", e))?;

    // Request a heartbeat so a wrong firmware version is reported at once.
    let hb_request = ToBoard {
        msg: Some(Msg::RequestHb(true)),
    };
    serial_tx
        .write_all(&encode_to_board(&hb_request))
        .await
        .map_err(|e| Error::io("writing serial port", e))?;

    tokio::select! {
        res = serial_to_tap(serial_rx, tap.clone(), last_hb.clone()) => res,
        res = tap_to_serial(serial_tx, tap) => res,
    }
}

// -- Tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const WIFI_FRAME: [u8; 448] = [
        0x88, 0x00, 0x00, 0x00, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xae, 0x93, 0x1b, 0xf6, 0x5e,
        0x6b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xf0, 0x18, 0x25, 0x00, 0xaa, 0xaa, 0x03, 0x00,
        0x00, 0x00, 0x89, 0x47, 0x12, 0x00, 0x05, 0x01, 0x03, 0x81, 0x00, 0x40, 0x03, 0x80, 0x81,
        0xae, 0x20, 0x50, 0x02, 0x80, 0x00, 0x8a, 0x01, 0x00, 0x14, 0x00, 0xae, 0x93, 0x1b, 0xf6,
        0x5e, 0x6b, 0x34, 0x84, 0xd5, 0x2f, 0x1d, 0x1c, 0x8d, 0xf4, 0x05, 0x76, 0x43, 0x18, 0x87,
        0xd6, 0x02, 0xeb, 0x00, 0x00, 0xa0, 0x00, 0x07, 0xd1, 0x00, 0x00, 0x02, 0x02, 0x1b, 0xf6,
        0x5e, 0x6b, 0xd6, 0x53, 0x40, 0x5a, 0x58, 0x2e, 0xf2, 0x2e, 0x18, 0x03, 0x0c, 0x22, 0x34,
        0x22, 0xc8, 0x06, 0x42, 0x6f, 0x90, 0x58, 0x2e, 0xb0, 0xa3, 0xe6, 0xfe, 0x02, 0x96, 0x8a,
        0x7b, 0x37, 0xfe, 0xe9, 0xff, 0xce, 0x10, 0x3f, 0xff, 0x94, 0x19, 0x80, 0x10, 0x55, 0xfe,
        0x6a, 0x7d, 0xdd, 0x59, 0x00, 0x00, 0x13, 0x2f, 0xf0, 0xc3, 0xeb, 0x0e, 0xc6, 0x70, 0x00,
        0xcb, 0x7f, 0x7e, 0xdf, 0x49, 0x46, 0x33, 0x80, 0x06, 0xeb, 0xfc, 0x34, 0xfa, 0x74, 0xb2,
        0x00, 0x00, 0x31, 0x5f, 0xe4, 0x47, 0xd4, 0x91, 0x8c, 0xe0, 0x01, 0x92, 0xff, 0x2e, 0x3e,
        0x8b, 0xcc, 0x67, 0x00, 0x0c, 0x57, 0xfa, 0x41, 0xf4, 0x35, 0x64, 0x00, 0x00, 0x64, 0xbf,
        0xd7, 0x8f, 0xa4, 0x43, 0x19, 0xc0, 0x03, 0x1d, 0xfe, 0xcd, 0x7d, 0x53, 0xd8, 0xce, 0x00,
        0x16, 0x6f, 0xf6, 0x83, 0xeb, 0x04, 0xc6, 0x70, 0x00, 0xb0, 0x40, 0x01, 0x24, 0x00, 0x02,
        0x4e, 0xa5, 0x26, 0xe6, 0x53, 0xd4, 0x81, 0x01, 0x01, 0x80, 0x03, 0x00, 0x80, 0x04, 0x98,
        0xfb, 0xf3, 0xb8, 0xb8, 0xc2, 0x49, 0x10, 0x83, 0x00, 0x00, 0x00, 0x00, 0x00, 0x26, 0xb4,
        0xf4, 0x35, 0x84, 0x00, 0xa8, 0x01, 0x02, 0x80, 0x01, 0x24, 0x81, 0x04, 0x03, 0x01, 0x00,
        0x00, 0x80, 0x01, 0x25, 0x81, 0x05, 0x04, 0x01, 0x90, 0x1a, 0x25, 0x80, 0x80, 0x83, 0xdd,
        0xe9, 0xdd, 0x00, 0x4a, 0xc1, 0xa7, 0xfd, 0x3e, 0x0e, 0x9d, 0xb9, 0x76, 0x29, 0x5d, 0xed,
        0xeb, 0xd8, 0x62, 0x21, 0x89, 0xc2, 0x15, 0x78, 0xdf, 0xf4, 0xe8, 0xd6, 0xc1, 0x9e, 0x31,
        0xac, 0x80, 0x80, 0xec, 0xfa, 0x1c, 0x10, 0xde, 0xae, 0xea, 0x93, 0x5f, 0x69, 0x4a, 0xd2,
        0xe8, 0xe4, 0xe5, 0x96, 0xc0, 0xb7, 0x2d, 0x10, 0xb0, 0xc7, 0x87, 0x44, 0x58, 0x65, 0xdc,
        0x7d, 0xec, 0xc5, 0xf4, 0x7e, 0x7a, 0x93, 0x89, 0x71, 0xdb, 0xa1, 0x79, 0xc4, 0xc4, 0x3c,
        0x6b, 0x55, 0xf1, 0xc3, 0x27, 0x33, 0xad, 0x35, 0x09, 0xe5, 0x5d, 0x9f, 0x0d, 0xa2, 0xe1,
        0x4c, 0x8b, 0x37, 0xa4, 0x3b, 0x46, 0xb7, 0x80, 0x82, 0x43, 0x73, 0x00, 0xa4, 0xb7, 0x76,
        0x33, 0x90, 0xab, 0xfa, 0x58, 0xac, 0x1a, 0x29, 0x0a, 0x61, 0x63, 0xfa, 0xa8, 0xe9, 0x4c,
        0xfb, 0xf5, 0x97, 0x5a, 0x8b, 0xfe, 0xae, 0xbb, 0x96, 0x45, 0xf3, 0x9d, 0x16, 0x70, 0xab,
        0x65, 0x4e, 0x0e, 0x0f, 0xf7, 0xca, 0x4c, 0x15, 0xf8, 0xd8, 0xb8, 0x5e, 0xc9, 0x8d, 0x61,
        0x0d, 0x93, 0xca, 0xa7, 0x5f, 0x87, 0x5e, 0xc9, 0xf0, 0x5f, 0xa5, 0x44, 0x6f,
    ];

    #[test]
    fn roundtrip() {
        let eth = wifi_to_ethernet(&WIFI_FRAME).expect("sample frame converts");
        let wifi_back = ethernet_to_wifi(&eth).expect("ethernet frame converts");
        assert_eq!(
            wifi_back.as_slice(),
            &WIFI_FRAME[..],
            "round-trip 802.11 -> Ethernet -> 802.11 must be lossless",
        );
    }

    #[test]
    fn drops_frame_without_llc_snap() {
        // QoS data header (26 bytes) followed by a body that is not LLC/SNAP.
        let mut frame = vec![0x88, 0x00, 0x00, 0x00];
        frame.extend_from_slice(&[0xff; 6]); // address 1
        frame.extend_from_slice(&[0x02; 6]); // address 2
        frame.extend_from_slice(&[0xff; 6]); // address 3
        frame.extend_from_slice(&[0x00, 0x00]); // sequence control
        frame.extend_from_slice(&[0x00, 0x00]); // QoS control
        frame.extend_from_slice(&[0x01, 0x02, 0x03]); // body
        assert!(matches!(wifi_to_ethernet(&frame), Err(Skip::NoSnapHeader)));
    }

    #[test]
    fn validates_channel_range() {
        assert_eq!(parse_channel("172"), Ok(172));
        assert_eq!(parse_channel("180"), Ok(180));
        assert_eq!(parse_channel("184"), Ok(184));
        assert!(parse_channel("171").is_err());
        assert!(parse_channel("173").is_err());
        assert!(parse_channel("185").is_err());
        assert!(parse_channel("abc").is_err());
        assert_eq!(channel_freq_mhz(180), 5900);
        assert_eq!(channel_freq_mhz(182), 5910);
    }
}
