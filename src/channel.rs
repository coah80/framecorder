use std::path::Path;

pub const SOURCE: &str = ".local/share/framecorder/source";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Release,
    Nightly,
}

impl Channel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Release => "release",
            Self::Nightly => "nightly",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "release" => Some(Self::Release),
            "nightly" => Some(Self::Nightly),
            _ => None,
        }
    }

    pub fn from_source(source: &str) -> Self {
        if source.contains("dev-build") { Self::Nightly } else { Self::Release }
    }

    pub fn read(home: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(home.join(SOURCE)) {
            Ok(source) => Ok(Self::from_source(&source)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::Release),
            Err(e) => Err(e),
        }
    }
}
