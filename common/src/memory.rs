//! The memory strategy a program is compiled for (`--memory`,
//! `docs/internals/memory-strategy.md`). The compiler reads its capabilities
//! to decide which ownership events it lowers to code; the runtime reads them
//! to decide what it keeps and frees. An archive records the strategy, so the
//! code and the runtime always agree.

/// A program's memory strategy. Only the built-in ones for now; the
/// `mem::Strategy` trait of plan step 2 replaces this with any registered
/// strategy.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum MemoryStrategy {
    /// Reference counts with compiler elision, reuse in place, early frees
    /// and the cycle collector (`docs/internals/memory.md`). The default.
    #[default]
    Counting,
    /// Nothing is counted and nothing is freed: an arena that lives as long
    /// as the program. Copy-on-write falls back to the sticky shared flag.
    /// `drop` still runs at the end of the owning scope. Experimental.
    NoFree,
}

impl MemoryStrategy {
    /// Every strategy, in the order of their archive codes.
    pub const ALL: [Self; 2] = [Self::Counting, Self::NoFree];

    /// The name `--memory` takes.
    pub fn name(self) -> &'static str {
        match self {
            Self::Counting => "rc",
            Self::NoFree => "none",
        }
    }

    /// The name `#[memory(Name)]` on `fn main` gives it.
    pub fn type_name(self) -> &'static str {
        match self {
            Self::Counting => "Counting",
            Self::NoFree => "NoFree",
        }
    }

    /// The strategy `#[memory(Name)]` names.
    pub fn from_type_name(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|m| m.type_name() == s).ok_or_else(|| {
            let names: Vec<String> = Self::ALL.iter().map(|m| format!("`{}`", m.type_name())).collect();
            format!("unknown memory strategy `{s}` (expected {})", names.join(" or "))
        })
    }

    /// The strategy `--memory NAME` names.
    pub fn parse(s: &str) -> Result<Self, String> {
        Self::ALL.into_iter().find(|m| m.name() == s).ok_or_else(|| {
            let names: Vec<&str> = Self::ALL.iter().map(|m| m.name()).collect();
            format!("invalid --memory `{s}` (expected {})", names.join("|"))
        })
    }

    /// The byte an archive records it as.
    pub fn code(self) -> u8 {
        match self {
            Self::Counting => 0,
            Self::NoFree => 1,
        }
    }

    /// The strategy an archive's byte records, `None` for one this build
    /// does not know.
    pub fn from_code(code: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.code() == code)
    }

    /// Owners are counted: the compiler inserts count operations and reuse,
    /// and copy-on-write asks the count whether a shared object has one
    /// owner left.
    pub fn counts(self) -> bool {
        matches!(self, Self::Counting)
    }

    /// Memory is given back before the program ends: early frees free.
    pub fn frees(self) -> bool {
        matches!(self, Self::Counting)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_codes_round_trip() {
        for m in MemoryStrategy::ALL {
            assert_eq!(MemoryStrategy::parse(m.name()), Ok(m));
            assert_eq!(MemoryStrategy::from_code(m.code()), Some(m));
        }
        assert!(MemoryStrategy::parse("gc").is_err());
        for m in MemoryStrategy::ALL {
            assert_eq!(MemoryStrategy::from_type_name(m.type_name()), Ok(m));
        }
        assert!(MemoryStrategy::from_type_name("rc").is_err());
        assert_eq!(MemoryStrategy::from_code(200), None);
    }
}
