//! Random ids, written as a prefix and 32 lowercase hex digits. The written
//! form is also the directory name.

use std::fmt;
use std::str::FromStr;

/// The text is not an id of the expected kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ParseIdError;

impl fmt::Display for ParseIdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a valid id")
    }
}

impl std::error::Error for ParseIdError {}

pub(crate) fn random_bytes() -> std::io::Result<[u8; 16]> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(std::io::Error::other)?;
    Ok(bytes)
}

macro_rules! id {
    ($(#[$doc:meta])* $name:ident, $prefix:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, Hash)]
        pub struct $name([u8; 16]);

        impl $name {
            pub(crate) fn random() -> std::io::Result<Self> {
                random_bytes().map(Self)
            }

            pub fn bytes(&self) -> &[u8; 16] {
                &self.0
            }

            pub fn from_bytes(bytes: [u8; 16]) -> Self {
                Self(bytes)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!($prefix, "{:032x}"), u128::from_be_bytes(self.0))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                fmt::Display::fmt(self, f)
            }
        }

        impl FromStr for $name {
            type Err = ParseIdError;

            fn from_str(text: &str) -> Result<Self, ParseIdError> {
                let hex = text.strip_prefix($prefix).ok_or(ParseIdError)?;
                let strict = hex.len() == 32
                    && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
                if !strict {
                    return Err(ParseIdError);
                }
                u128::from_str_radix(hex, 16)
                    .map(|n| Self(n.to_be_bytes()))
                    .map_err(|_| ParseIdError)
            }
        }
    };
}

id!(
    /// A worker: the owner of stores.
    WorkerId,
    "wrk_"
);
id!(
    /// A store: one database.
    StoreId,
    "sto_"
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_reads_back_from_its_text() {
        let text = "sto_00000000000000000123456789abcdef";
        assert_eq!(text.parse::<StoreId>().unwrap().to_string(), text);
    }

    #[test]
    fn anything_but_the_exact_form_is_refused() {
        for text in [
            "",
            "sto_",
            "wrk_00000000000000000123456789abcdef",
            "sto_00000000000000000123456789ABCDEF",
            "sto_0000000000000000123456789abcdef",
            "sto_000000000000000000123456789abcdef",
            "sto_+0000000000000000123456789abcdef",
            "sto_../../0000000000000000000000000a",
        ] {
            assert_eq!(text.parse::<StoreId>(), Err(ParseIdError), "{text}");
        }
    }
}
