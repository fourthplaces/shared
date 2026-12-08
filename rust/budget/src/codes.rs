//! One closed set written once: the enum, every member in order (`ALL`), the text each one writes
//! (`as_col`) and the one way back (`from_col`, a search of `ALL`). A stored code (a `state`, a
//! `charge`, a function's `o_outcome`) is parsed here and nowhere else, so no reader holds a copy
//! of the writer's spelling that can drift from it; the table's CHECK is the database's side of the
//! same list. Only the Postgres half reads a code back, so the impls exist with feature `pg`.

macro_rules! code_enum {
    ($(#[$m:meta])* $vis:vis enum $name:ident { $($(#[$vm:meta])* $v:ident => $s:literal,)+ }) => {
        $(#[$m])*
        $vis enum $name {
            $($(#[$vm])* $v),+
        }

        #[cfg(feature = "pg")]
        impl $name {
            pub(crate) const ALL: &'static [$name] = &[$($name::$v),+];

            pub(crate) const fn as_col(self) -> &'static str {
                match self {
                    $($name::$v => $s),+
                }
            }

            pub(crate) fn from_col(s: &str) -> Option<$name> {
                Self::ALL.iter().copied().find(|v| v.as_col() == s)
            }
        }
    };
}

/// The same `ALL` and `from_col` for a public enum that must keep its own writer (`Limit::name` is
/// published API, in a build with no `pg`): the writer is named, never copied.
macro_rules! code_set {
    ($name:ident, $writer:ident, [$($v:ident),+ $(,)?]) => {
        #[cfg(feature = "pg")]
        impl $name {
            pub(crate) const ALL: &'static [$name] = &[$($name::$v),+];

            pub(crate) fn from_col(s: &str) -> Option<$name> {
                Self::ALL.iter().copied().find(|v| v.$writer() == s)
            }
        }
    };
}
