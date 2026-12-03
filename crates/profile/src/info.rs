//! What the API serves about a profile: `GET {m}/features` and the
//! `profile` piece of the module state.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::{Param, Profile, UsbMode};

/// Which profile a module uses: `{"id", "name", "file"}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct ProfileInfo {
    /// Profile id.
    pub id: String,
    /// Profile name.
    pub name: String,
    /// The file it was loaded from.
    pub file: String,
}

/// One feature for the UI.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FeatureInfo {
    /// Feature name.
    pub name: String,
    /// Shown to the user.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub doc: String,
    /// manual, community or inferred.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// Tried on real hardware.
    pub verified: bool,
    /// The feature can be read.
    pub query: bool,
    /// Set variants, sorted; empty = read only.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub variants: Vec<String>,
    /// Parameters the set commands take.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub params: BTreeMap<String, Param>,
    /// Takes effect after a reboot.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub reboot: bool,
    /// Survives a reboot (absent = unknown).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub saved: Option<bool>,
    /// warn / danger: confirm before applying.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub level: String,
    /// Why it is risky.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub reason: String,
}

/// The feature list of a module (`GET {m}/features`):
/// `{"profile"?, "usb_modes"?, "usb_prefer"?, "features": [...]}`.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FeatureList {
    /// The matched profile; absent = none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<ProfileInfo>,
    /// USB modes of the module.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub usb_modes: Vec<UsbMode>,
    /// Host kind -> preferred `usb_modes` value.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub usb_prefer: BTreeMap<String, i64>,
    /// Sorted by name; `[]` when there is no profile.
    pub features: Vec<FeatureInfo>,
}

impl Profile {
    /// `{"id", "name", "file"}`.
    pub fn info(&self) -> ProfileInfo {
        ProfileInfo { id: self.id.clone(), name: self.name.clone(), file: self.file.clone() }
    }

    /// One feature for the UI (`None` if the profile has no such feature).
    pub fn feature_info(&self, name: &str) -> Option<FeatureInfo> {
        let f = self.features.get(name)?;
        Some(FeatureInfo {
            name: name.to_string(),
            doc: f.doc.clone(),
            source: f.source.clone(),
            verified: f.verified,
            query: !f.query.is_empty(),
            variants: self.variants(name).into_iter().map(String::from).collect(),
            params: f.params.clone(),
            reboot: f.reboot,
            saved: f.saved,
            level: f.level.clone(),
            reason: f.reason.clone(),
        })
    }

    /// Everything the profile offers, for `GET {m}/features`.
    pub fn feature_list(&self) -> FeatureList {
        FeatureList {
            profile: Some(self.info()),
            usb_modes: self.usb_modes.clone(),
            usb_prefer: self.usb_prefer.clone(),
            features: self.features.keys().filter_map(|n| self.feature_info(n)).collect(),
        }
    }
}
