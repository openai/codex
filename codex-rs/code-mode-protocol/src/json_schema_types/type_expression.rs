//! Print TypeScript unions and intersections with the parentheses their nesting requires.
//! Object bodies, literals, and other delimited types are opaque to this printer.

use std::fmt;
use std::fmt::Write as _;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum TypeExpression {
    Atom(String),
    AnnotatedAtom {
        ty: &'static str,
        annotation: String,
    },
    Union(Vec<Self>),
    Intersection(Vec<Self>),
}

impl TypeExpression {
    pub(super) fn atom(source: impl Into<String>) -> Self {
        Self::Atom(source.into())
    }

    pub(super) fn unknown() -> Self {
        Self::atom("unknown")
    }

    pub(super) fn is_unknown(&self) -> bool {
        matches!(self, Self::Atom(source) if source == "unknown")
    }

    // A typed union branch can repeat its base with a constraint. Only the
    // plain base is redundant, since dropping the annotation loses the limit.
    pub(super) fn includes(&self, base: &Self) -> bool {
        match (self, base) {
            (Self::AnnotatedAtom { ty, .. }, Self::Atom(base)) => *ty == base,
            _ => self == base,
        }
    }

    pub(super) fn union(mut terms: Vec<Self>) -> Self {
        match terms.len() {
            1 => terms.remove(0),
            _ => Self::Union(terms),
        }
    }

    pub(super) fn intersection(mut terms: Vec<Self>) -> Self {
        match terms.len() {
            1 => terms.remove(0),
            _ => Self::Intersection(terms),
        }
    }

    /// Charge exactly the bytes Display would write, without allocating the rendered type.
    pub(super) fn rendered_len(&self) -> usize {
        if let Self::Atom(source) = self {
            return source.len();
        }
        let mut bytes = ByteCount(0);
        let _ = write!(bytes, "{self}");
        bytes.0
    }
}

impl fmt::Display for TypeExpression {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (terms, operator) = match self {
            Self::Union(terms) => (terms, " | "),
            Self::Intersection(terms) => (terms, " & "),
            Self::Atom(source) => return f.write_str(source),
            Self::AnnotatedAtom { ty, annotation } => return write!(f, "{ty} /* {annotation} */"),
        };
        for (index, term) in terms.iter().enumerate() {
            if index > 0 {
                f.write_str(operator)?;
            }
            if matches!((self, term), (Self::Intersection(_), Self::Union(_))) {
                write!(f, "({term})")?;
            } else {
                write!(f, "{term}")?;
            }
        }
        Ok(())
    }
}

struct ByteCount(usize);

impl fmt::Write for ByteCount {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        self.0 = self.0.saturating_add(s.len());
        Ok(())
    }
}
