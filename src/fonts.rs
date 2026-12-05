use std::{collections::HashMap, sync::Arc};

use parley::fontique::{Blob, Collection, CollectionOptions};

use crate::{Error, Result};

/// Fonts available to templates, referred to by alias (`font: "title"`).
///
/// Every added font also takes part in fallback: characters missing from the
/// chosen font (another script, emoji, ...) are drawn with another added font.
#[derive(Clone)]
pub struct Fonts {
    pub(crate) collection: Collection,
    aliases: HashMap<String, String>,
    /// Family names in the order they were added, for fallback.
    families: Vec<String>,
    default: Option<String>,
}

impl Default for Fonts {
    fn default() -> Self {
        Self {
            // Only the fonts added here: never the fonts installed on the machine
            collection: Collection::new(CollectionOptions {
                shared: false,
                system_fonts: false,
            }),
            aliases: HashMap::new(),
            families: Vec::new(),
            default: None,
        }
    }
}

impl Fonts {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a font file (TTF/OTF/TTC) under `alias`. The first font added is the default.
    pub fn add(&mut self, alias: impl Into<String>, data: impl Into<Vec<u8>>) -> Result<&mut Self> {
        let alias = alias.into();
        let blob = Blob::new(Arc::new(data.into()));
        let registered = self.collection.register_fonts(blob, None);
        let family = registered
            .first()
            .and_then(|(id, _)| self.collection.family_name(*id))
            .map(str::to_string)
            .ok_or_else(|| Error::InvalidFont(alias.clone()))?;
        if self.default.is_none() {
            self.default = Some(alias.clone());
        }
        if !self.families.contains(&family) {
            self.families.push(family.clone());
        }
        self.aliases.insert(alias, family);
        Ok(self)
    }

    /// Makes `alias` the font used when a node sets no `font`.
    pub fn set_default(&mut self, alias: &str) -> Result<&mut Self> {
        if !self.aliases.contains_key(alias) {
            return Err(Error::UnknownFont {
                path: "Fonts::set_default".into(),
                font: alias.into(),
            });
        }
        self.default = Some(alias.to_string());
        Ok(self)
    }

    /// Family name behind an alias.
    pub fn family(&self, alias: &str) -> Option<&str> {
        self.aliases.get(alias).map(String::as_str)
    }

    pub fn default_alias(&self) -> Option<&str> {
        self.default.as_deref()
    }

    pub fn aliases(&self) -> impl Iterator<Item = &str> {
        self.aliases.keys().map(String::as_str)
    }

    pub fn is_empty(&self) -> bool {
        self.aliases.is_empty()
    }

    /// All family names, in the order their fonts were added.
    pub(crate) fn families(&self) -> &[String] {
        &self.families
    }
}

impl std::fmt::Debug for Fonts {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Fonts")
            .field("aliases", &self.aliases)
            .field("default", &self.default)
            .finish()
    }
}
