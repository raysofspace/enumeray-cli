mod reader;

use serde::{Deserialize, Serialize};

pub(crate) use reader::read;

pub(crate) const RECORD_BYTES: usize = 65_536;
pub(crate) const MAX_OFFSET: u64 = 9_007_199_254_740_991;
pub(crate) const MARKER: &[u8] = b"[enumeray: log limit reached]\n";
pub(crate) const CAPTURE_BYTES: usize = if cfg!(enumeray_log_fixture) {
    512
} else {
    1 << 30
};

#[derive(Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(crate) enum Filter {
    #[default]
    All,
    Only(Stream),
}

impl Filter {
    fn name(self) -> &'static str {
        match self {
            Self::All => "all",
            Self::Only(stream) => stream.name(),
        }
    }

    fn includes(self, stream: Stream) -> bool {
        match self {
            Self::All => true,
            Self::Only(selected) => stream == selected,
        }
    }
}

pub(crate) struct Options {
    pub selector: Option<String>,
    pub filter: Filter,
    pub follow: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Record {
    offset: u64,
    stream: Stream,
    data: String,
}
