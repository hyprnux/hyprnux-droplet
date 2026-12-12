//! A bound on what a YAML document expands to.
//!
//! A `droplet.yaml` is capped in bytes before it is read, but YAML anchors
//! and aliases let a few hundred bytes stand for a document many times
//! larger: the parser replays the anchored node at every alias. The cap on
//! the file would then say nothing about the work and the memory of the
//! parse, which root does.
//!
//! The check walks the document once with a visitor that keeps nothing and
//! adds up what the parser hands it: one unit per node and one per byte of
//! text. The parser replays aliases lazily, so the walk ends at the first
//! unit over the limit, long before an expansion is built. A document with
//! no alias spends about what the file holds, because every node and every
//! byte of text comes from a byte of the file; only an alias can spend much
//! more. This is why the rule is a bound and not a ban on the `*` sign: a
//! `*` in a quoted string, a comment or a block of text is not an alias, and
//! the parser, which already knows the difference, is the one to say. Reading
//! the text for the sign would have to redo that work (quotes, comments,
//! block scalars, flow collections) and one missed case would be a way
//! around the cap.

use std::cell::Cell;
use std::fmt;

use serde::de::{
    self, DeserializeSeed, Deserializer, EnumAccess, IgnoredAny, MapAccess, SeqAccess,
    VariantAccess, Visitor,
};

/// What one walk has spent, against its limit.
#[derive(Clone, Copy)]
struct Budget<'a> {
    spent: &'a Cell<usize>,
    limit: usize,
}

impl Budget<'_> {
    /// Adds `cost`. Past the limit the walk is ended with an error, which
    /// nobody reads: the caller looks at the counter.
    fn spend<E: de::Error>(&self, cost: usize) -> Result<(), E> {
        let spent = self.spent.get().saturating_add(cost);
        self.spent.set(spent);
        if spent > self.limit {
            return Err(E::custom("the document expands past its bound"));
        }
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for Budget<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Budget<'_> {
    type Value = ();

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a YAML node")
    }

    fn visit_bool<E: de::Error>(self, _: bool) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_i64<E: de::Error>(self, _: i64) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_i128<E: de::Error>(self, _: i128) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_u64<E: de::Error>(self, _: u64) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_u128<E: de::Error>(self, _: u128) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_f64<E: de::Error>(self, _: f64) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<(), E> {
        self.spend(text.len().saturating_add(1))
    }

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.spend(1)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.spend::<A::Error>(1)?;
        while seq.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.spend::<A::Error>(1)?;
        while map.next_key_seed(self)?.is_some() {
            map.next_value_seed(self)?;
        }
        Ok(())
    }

    /// A tagged node: the tag is not counted, the node under it is.
    fn visit_enum<A: EnumAccess<'de>>(self, data: A) -> Result<(), A::Error> {
        let (_, variant) = data.variant::<IgnoredAny>()?;
        variant.newtype_variant_seed(self)
    }
}

/// Whether `content` spends more than `limit` units (nodes plus bytes of
/// text) once its aliases are replayed. A document that is not valid YAML, or
/// that has more than one document, ends the walk early and spends little:
/// it is `false` here, and the parse that follows reports what is wrong.
pub(crate) fn expands_past(content: &str, limit: usize) -> bool {
    let spent = Cell::new(0);
    let budget = Budget {
        spent: &spent,
        limit,
    };
    let _ = budget.deserialize(serde_yaml::Deserializer::from_str(content));
    spent.get() > limit
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `rows` anchored items, then `copies` aliases of them: a few
    /// kilobytes that stand for `rows * copies` nodes.
    fn amplified(rows: usize, copies: usize) -> String {
        let items = vec!["x"; rows].join(", ");
        let refs = vec!["*rows"; copies].join(", ");
        format!("rows: &rows [{items}]\ncopies: [{refs}]\n")
    }

    // The limit given is the one the walk keeps to: a document of a few
    // hundred bytes that replays its anchor many times is past twice its
    // own size, and the same rows without the aliases are not.
    #[test]
    fn test_aliases_that_amplify_the_document_are_past_the_bound() {
        let bomb = amplified(100, 50);
        assert!(bomb.len() < 1024);
        assert!(expands_past(&bomb, bomb.len() * 2));

        let plain = format!(
            "rows: [{}]\ncopies: [{}]\n",
            vec!["x"; 100].join(", "),
            vec!["x"; 50].join(", ")
        );
        assert!(!expands_past(&plain, plain.len() * 2));
    }

    // A `*` or a `&` that is only text is not an alias: in a quoted string,
    // in a comment, in a flow list of quoted strings, or in the middle of a
    // plain value, whatever its place in the line.
    #[test]
    fn test_a_star_in_text_is_not_an_alias() {
        let text = "name: x\n\
                    description: \"a * b and *c and &d\"\n\
                    note: 'it''s *fine*'\n\
                    # a comment with *x and &y\n\
                    plain: a *b\n\
                    list: [\"*q\", '&r']\n\
                    block: |\n  *x: not an alias\n  \"never closed\n";
        assert!(!expands_past(text, text.len() * 2));
    }

    // A small alias is allowed: it stays inside the bound the file sets.
    #[test]
    fn test_a_small_alias_stays_inside_the_bound() {
        let text = "a: &x foo\nb: *x\n";
        assert!(!expands_past(text, text.len() * 2));
    }

    // What is not YAML, or is not one document, is not this check's to
    // refuse: it ends early and leaves the error to the parse.
    #[test]
    fn test_a_broken_document_is_left_to_the_parse() {
        assert!(!expands_past("a: [\n", 100));
        assert!(!expands_past("a: 1\n---\nb: 2\n", 100));
        assert!(!expands_past("", 100));
    }
}
