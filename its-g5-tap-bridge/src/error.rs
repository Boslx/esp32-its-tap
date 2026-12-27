use thiserror::Error;

/// A fatal problem: the serial link must be reopened, or the bridge cannot start.
#[derive(Error, Debug)]
pub enum Error {
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },

    #[error("serial port {port} at {baud} baud: {source}")]
    SerialPort {
        port: String,
        baud: u32,
        #[source]
        source: serialport::Error,
    },

    #[error("serial stream: {0}")]
    Framing(#[from] prost::DecodeError),

    /// An 802.11 frame from the board is skipped. See `source` for the reason.
    #[error("dropping 802.11 frame: {0}")]
    DroppedWifiFrame(#[source] Skip),

    /// An Ethernet frame from the TAP is skipped. See `source` for the reason.
    #[error("dropping Ethernet frame: {0}")]
    DroppedEthernetFrame(#[source] Skip),

    /// A serial message is skipped. See `source` for the reason.
    #[error("dropping serial message: {0}")]
    DroppedMessage(#[source] Skip),
}

/// Why a single frame or message is skipped. The link itself stays up.
#[derive(Error, Debug)]
pub enum Skip {
    #[error(transparent)]
    WifiParse(#[from] libwifi::error::Error),

    #[error("not a QoS data frame")]
    NotQosData,

    #[error("no source address")]
    NoSourceAddress,

    #[error("no LLC/SNAP header")]
    NoSnapHeader,

    #[error(transparent)]
    Ethernet(#[from] etherparse::err::LenError),

    #[error("{len} bytes exceeds the board limit of {max} bytes")]
    TooLarge { len: usize, max: usize },

    #[error("received frame carries no 802.11 data")]
    NoFrameData,

    #[error("message carries no content")]
    EmptyMessage,
}

impl Error {
    pub fn io(context: &'static str, source: std::io::Error) -> Self {
        Error::Io { context, source }
    }
}

/// Largest protobuf frame the board sends (`MAX_PROTOBUF_SIZE` in the firmware).
pub const MAX_PROTOBUF_SIZE: u32 = 3000;

pub type Result<T> = std::result::Result<T, Error>;
pub type SkipResult<T> = std::result::Result<T, Skip>;
