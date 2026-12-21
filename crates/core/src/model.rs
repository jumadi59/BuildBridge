use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::str::FromStr;

/// Supported source frameworks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Framework {
    #[serde(rename = "unity")]
    Unity,
    #[serde(rename = "flutter")]
    Flutter,
    #[serde(rename = "kmp")]
    Kmp,
    #[serde(rename = "native-ios")]
    NativeIos,
}

impl Framework {
    pub const ALL: [Framework; 4] = [Self::Unity, Self::Flutter, Self::Kmp, Self::NativeIos];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unity => "unity",
            Self::Flutter => "flutter",
            Self::Kmp => "kmp",
            Self::NativeIos => "native-ios",
        }
    }
}

impl fmt::Display for Framework {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Framework {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ALL
            .into_iter()
            .find(|f| f.as_str() == s)
            .ok_or_else(|| format!("unknown framework `{s}`"))
    }
}

/// How long an `export-ios` job (a cold Unity import plus the Xcode export) may run, as agreed by the worker
/// (its exporter declares it, see `BuildAdapter::timeout`) and the client's own export. It replaces the
/// generic job timeout for that target only.
pub const EXPORT_IOS_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// What a job should produce.
///
/// `ExportIos` is a per-job role, never a manifest value: a Unity project is exported to an
/// Xcode project (no build number, no Apple stages) for a later build on a Mac. Older agents
/// and clients do not know it and refuse such a row or listing.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Target {
    Build,
    Testflight,
    #[serde(rename = "export-ios")]
    ExportIos,
}

impl Target {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Build => "build",
            Self::Testflight => "testflight",
            Self::ExportIos => "export-ios",
        }
    }
}

impl FromStr for Target {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "build" => Ok(Self::Build),
            "testflight" => Ok(Self::Testflight),
            "export-ios" => Ok(Self::ExportIos),
            _ => Err(format!("unknown target `{s}`")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Platform {
    #[default]
    Ios,
    Android,
}

impl Platform {
    pub const ALL: [Platform; 2] = [Platform::Ios, Platform::Android];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Android => "android",
        }
    }

    /// Whether `s` is a well formed application identifier for this platform.
    ///
    /// iOS bundle ids allow `-` but not `_`; Android applicationIds allow `_`
    /// but not `-`, and every segment must start with a letter.
    pub fn is_valid_app_id(self, s: &str) -> bool {
        if s.len() > 155 {
            return false;
        }
        let labels: Vec<&str> = s.split('.').collect();
        if labels.len() < 2 {
            return false;
        }
        labels.iter().all(|l| match self {
            Self::Ios => {
                !l.is_empty() && !l.starts_with('-') && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            }
            Self::Android => {
                l.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
                    && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            }
        })
    }
}

impl FromStr for Platform {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "ios" => Ok(Self::Ios),
            "android" => Ok(Self::Android),
            _ => Err(format!("unknown platform `{s}`")),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LogLevel {
    Debug,
    Info,
    Warn,
    Error,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Warn => "warn",
            Self::Error => "error",
        }
    }
}

impl FromStr for LogLevel {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "debug" => Ok(Self::Debug),
            "info" => Ok(Self::Info),
            "warn" => Ok(Self::Warn),
            "error" => Ok(Self::Error),
            _ => Err(format!("unknown log level `{s}`")),
        }
    }
}

/// Either `auto` (worker reserves the next number) or a fixed positive integer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum BuildNumberSpec {
    #[default]
    Auto,
    Fixed(u32),
}

impl Serialize for BuildNumberSpec {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Self::Auto => s.serialize_str("auto"),
            Self::Fixed(n) => s.serialize_u32(*n),
        }
    }
}

impl<'de> Deserialize<'de> for BuildNumberSpec {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = BuildNumberSpec;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("`auto` or a positive integer build number")
            }
            fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
                match u32::try_from(v) {
                    Ok(n) if n > 0 => Ok(BuildNumberSpec::Fixed(n)),
                    _ => Err(E::custom("build number must be between 1 and 4294967295")),
                }
            }
            fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
                u64::try_from(v)
                    .map_err(|_| E::custom("build number must be positive"))
                    .and_then(|v| self.visit_u64(v))
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
                v.parse().map_err(E::custom)
            }
        }
        d.deserialize_any(V)
    }
}

impl FromStr for BuildNumberSpec {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s == "auto" {
            return Ok(Self::Auto);
        }
        match s.parse::<u32>() {
            Ok(n) if n > 0 => Ok(Self::Fixed(n)),
            _ => Err("build number must be `auto` or a positive integer".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_ios_target_spelling_is_consistent() {
        for t in [Target::Build, Target::Testflight, Target::ExportIos] {
            let quoted = format!("\"{}\"", t.as_str());
            assert_eq!(t.as_str().parse::<Target>().unwrap(), t);
            assert_eq!(serde_json::to_string(&t).unwrap(), quoted);
            assert_eq!(serde_json::from_str::<Target>(&quoted).unwrap(), t);
        }
        assert_eq!(serde_json::to_string(&Target::ExportIos).unwrap(), "\"export-ios\"");
        assert!(serde_json::from_str::<Target>("\"exportios\"").is_err());
        assert!("exportios".parse::<Target>().is_err());
    }

    #[test]
    fn build_number_parsing() {
        assert_eq!("auto".parse::<BuildNumberSpec>().unwrap(), BuildNumberSpec::Auto);
        assert_eq!("42".parse::<BuildNumberSpec>().unwrap(), BuildNumberSpec::Fixed(42));
        assert!("0".parse::<BuildNumberSpec>().is_err());
        assert!("-1".parse::<BuildNumberSpec>().is_err());
        assert!("1.5".parse::<BuildNumberSpec>().is_err());
    }

    #[test]
    fn build_number_serde() {
        assert_eq!(
            serde_json::from_str::<BuildNumberSpec>("\"auto\"").unwrap(),
            BuildNumberSpec::Auto
        );
        assert_eq!(
            serde_json::from_str::<BuildNumberSpec>("7").unwrap(),
            BuildNumberSpec::Fixed(7)
        );
        assert_eq!(
            serde_json::from_str::<BuildNumberSpec>("\"12\"").unwrap(),
            BuildNumberSpec::Fixed(12)
        );
        assert!(serde_json::from_str::<BuildNumberSpec>("0").is_err());
        assert!(serde_json::from_str::<BuildNumberSpec>("-3").is_err());
        assert_eq!(serde_json::to_string(&BuildNumberSpec::Fixed(5)).unwrap(), "5");
    }

    #[test]
    fn framework_roundtrip() {
        for f in Framework::ALL {
            assert_eq!(f.as_str().parse::<Framework>().unwrap(), f);
        }
    }

    #[test]
    fn platform_roundtrip_and_serde() {
        for p in Platform::ALL {
            assert_eq!(p.as_str().parse::<Platform>().unwrap(), p);
            assert_eq!(serde_json::to_string(&p).unwrap(), format!("\"{}\"", p.as_str()));
            assert_eq!(
                serde_json::from_str::<Platform>(&format!("\"{}\"", p.as_str())).unwrap(),
                p
            );
        }
        assert_eq!(Platform::default(), Platform::Ios);
        assert_eq!(Platform::Android.as_str(), "android");
        assert_ne!(Platform::Android.as_str(), "ios");
        assert!("windows".parse::<Platform>().is_err());
    }

    #[test]
    fn android_app_id_validation() {
        let a = Platform::Android;
        assert!(a.is_valid_app_id("com.a_b.c"));
        assert!(a.is_valid_app_id("com.example.app"));
        assert!(!a.is_valid_app_id("com.a-b"));
        assert!(!a.is_valid_app_id("1abc.def"));
        assert!(!a.is_valid_app_id("com.1abc"));
        assert!(!a.is_valid_app_id("com._a"));
        assert!(!a.is_valid_app_id("single"));
        assert!(!a.is_valid_app_id("com..a"));
        assert!(!a.is_valid_app_id(""));
        // iOS keeps its own rules: hyphen ok, underscore not.
        assert!(Platform::Ios.is_valid_app_id("com.a-b.c"));
        assert!(!Platform::Ios.is_valid_app_id("com.a_b.c"));
    }

    #[test]
    fn unsupported_platform_code() {
        use crate::ErrorCode;
        assert_eq!(ErrorCode::UnsupportedPlatform.as_str(), "unsupported_platform");
        assert_eq!(
            serde_json::to_string(&ErrorCode::UnsupportedPlatform).unwrap(),
            "\"unsupported_platform\""
        );
        assert!(!ErrorCode::UnsupportedPlatform.retryable());
    }
}
