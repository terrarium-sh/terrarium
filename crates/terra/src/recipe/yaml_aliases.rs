//! Bounding what a YAML document's aliases expand to, before a typed read builds it.

use super::MAX_RECIPE_BYTES;
use serde::de::{self, DeserializeSeed, Deserializer, Visitor};
use std::cell::Cell;

/// Walk `text` in order, charging each node and its text against the recipe size
/// limit, aliases expanded. `yaml_serde` copies an alias in full and caps only the
/// number of alias jumps, so a guest-written recipe or `terra.yaml` repeating a large
/// anchor would otherwise make the host allocate terabytes.
pub(super) fn refuse_oversized_expansion(text: &str) -> Result<(), yaml_serde::Error> {
    ExpandedSize(&Cell::new(MAX_RECIPE_BYTES)).deserialize(yaml_serde::Deserializer::from_str(text))
}

#[derive(Clone, Copy)]
struct ExpandedSize<'a>(&'a Cell<u64>);

impl ExpandedSize<'_> {
    fn spend<E: de::Error>(self, bytes: usize) -> Result<(), E> {
        let remaining = self.0.get().checked_sub(bytes as u64 + 1).ok_or_else(|| {
            E::custom(format!(
                "its aliases expand it past the {MAX_RECIPE_BYTES}-byte recipe limit"
            ))
        })?;
        self.0.set(remaining);
        Ok(())
    }
}

impl<'de> DeserializeSeed<'de> for ExpandedSize<'_> {
    type Value = ();

    fn deserialize<D: Deserializer<'de>>(self, written: D) -> Result<(), D::Error> {
        written.deserialize_any(self)
    }
}

macro_rules! charge_one_node {
    ($($visit:ident($scalar:ty)),*) => {$(
        fn $visit<E: de::Error>(self, _: $scalar) -> Result<(), E> {
            self.spend(0)
        }
    )*};
}

impl<'de> Visitor<'de> for ExpandedSize<'_> {
    type Value = ();

    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        formatter.write_str("a YAML document")
    }

    charge_one_node!(
        visit_bool(bool),
        visit_i64(i64),
        visit_i128(i128),
        visit_u64(u64),
        visit_u128(u128),
        visit_f64(f64)
    );

    fn visit_unit<E: de::Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_none<E: de::Error>(self) -> Result<(), E> {
        self.spend(0)
    }

    fn visit_str<E: de::Error>(self, text: &str) -> Result<(), E> {
        self.spend(text.len())
    }

    fn visit_seq<A: de::SeqAccess<'de>>(self, mut items: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while items.next_element_seed(self)?.is_some() {}
        Ok(())
    }

    fn visit_map<A: de::MapAccess<'de>>(self, mut entries: A) -> Result<(), A::Error> {
        self.spend(0)?;
        while entries.next_key_seed(self)?.is_some() {
            entries.next_value_seed(self)?;
        }
        Ok(())
    }

    fn visit_enum<A: de::EnumAccess<'de>>(self, tagged: A) -> Result<(), A::Error> {
        let ((), value) = tagged.variant_seed(self)?;
        de::VariantAccess::newtype_variant_seed(value, self)
    }
}
