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
