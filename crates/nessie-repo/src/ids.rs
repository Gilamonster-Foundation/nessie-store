//! Opaque identifiers minted by a repository implementation.

use std::fmt;

macro_rules! opaque_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(Vec<u8>);

        impl $name {
            /// Wrap the bytes an implementation minted. Callers outside an
            /// implementation never construct one. They receive it.
            #[must_use]
            pub fn from_bytes(bytes: impl Into<Vec<u8>>) -> Self {
                Self(bytes.into())
            }

            /// The raw bytes, for an implementation to map back to its own id.
            #[must_use]
            pub fn as_bytes(&self) -> &[u8] {
                &self.0
            }

            /// Read back what `Display` wrote. `None` for any other text.
            #[must_use]
            pub fn from_hex(text: &str) -> Option<Self> {
                let digit = |b: u8| char::from(b).to_digit(16).and_then(|d| u8::try_from(d).ok());
                let lower = !text.bytes().any(|b| b.is_ascii_uppercase());
                let pairs = text.as_bytes().chunks(2);
                let bytes = pairs.map(|pair| match *pair {
                    [high, low] => Some(digit(high)? << 4 | digit(low)?),
                    _ => None,
                });
                bytes.collect::<Option<_>>().filter(|_| lower).map(Self)
            }
        }

        impl fmt::Display for $name {
            /// Lowercase hex.
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                self.0.iter().try_for_each(|b| write!(f, "{b:02x}"))
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({self})", stringify!($name))
            }
        }
    };
}

opaque_id!(
    /// Names one immutable commit. Rewriting a change gives it a new `CommitId`.
    /// A commit that has landed on the trunk keeps its id.
    CommitId
);

opaque_id!(
    /// Names a change through every rewrite of it: saves, rebases and the
    /// resolution of a conflict all keep the `ChangeId` and replace the
    /// [`CommitId`].
    ChangeId
);

opaque_id!(
    /// Names one entry in the operation log.
    OperationId
);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_reads_back_from_its_text_and_from_nothing_else() {
        let id = CommitId::from_bytes([0x00, 0x9f, 0xff]);
        assert_eq!(CommitId::from_hex(&id.to_string()), Some(id));
        for bad in ["0", "0g", "009FFF", "../..", "é"] {
            assert_eq!(CommitId::from_hex(bad), None, "{bad}");
        }
    }

    #[test]
    fn ids_print_as_lowercase_hex() {
        let id = CommitId::from_bytes([0x00, 0xab, 0x10]);
        assert_eq!(id.to_string(), "00ab10");
        assert_eq!(format!("{id:?}"), "CommitId(00ab10)");
        assert_eq!(id.as_bytes(), &[0x00, 0xab, 0x10]);
    }

    #[test]
    fn ids_compare_by_bytes() {
        assert_eq!(
            ChangeId::from_bytes([1, 2]),
            ChangeId::from_bytes(vec![1, 2])
        );
        assert_ne!(OperationId::from_bytes([1]), OperationId::from_bytes([2]));
    }
}
