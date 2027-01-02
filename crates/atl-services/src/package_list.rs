// SPDX-License-Identifier: AGPL-3.0-or-later
//! The records of one [`crate::packages::Packages`] and what is worked out from them alone: the name and app id indices and the visibility grants. Nothing hands out the records mutably,
//! so a derived answer holds for the life of the list; a changed list is a new `PackageList`, which starts empty.

use std::collections::{BTreeMap, HashMap};
use std::ops::Deref;
use std::sync::atomic::{AtomicU8, Ordering};

use atl_services_types::permission;

use crate::packages::{PackageRecord, grants};

const UNKNOWN: u8 = 0;
const NO: u8 = 1;
const YES: u8 = 2;

#[derive(Debug, Default)]
pub(crate) struct PackageList {
    records: Vec<PackageRecord>,
    /// name -> index, the first in install order
    names: HashMap<String, usize>,
    /// app id -> indices in install order
    app_ids: BTreeMap<u32, Vec<usize>>,
    /// [`grants`] per (caller index, target index), filled at first ask. Relaxed: a cell publishes nothing but itself, and racing fills store one value.
    grants: Box<[AtomicU8]>,
    #[cfg(test)]
    computed: std::sync::atomic::AtomicUsize,
}

impl Deref for PackageList {
    type Target = [PackageRecord];

    fn deref(&self) -> &[PackageRecord] {
        &self.records
    }
}

impl PackageList {
    pub(crate) fn new(records: Vec<PackageRecord>) -> Self {
        let mut names = HashMap::with_capacity(records.len());
        let mut app_ids: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for (i, p) in records.iter().enumerate() {
            names.entry(p.name().to_owned()).or_insert(i);
            app_ids
                .entry(permission::app_id(p.uid))
                .or_default()
                .push(i);
        }
        let grants = (0..records.len() * records.len())
            .map(|_| AtomicU8::new(UNKNOWN))
            .collect();
        PackageList {
            records,
            names,
            app_ids,
            grants,
            #[cfg(test)]
            computed: Default::default(),
        }
    }

    pub(crate) fn index_of(&self, name: &str) -> Option<usize> {
        self.names.get(name).copied()
    }

    /// Indices of the packages whose uid has `app_id`.
    pub(crate) fn of_app_id(&self, app_id: u32) -> &[usize] {
        self.app_ids.get(&app_id).map_or(&[], Vec::as_slice)
    }

    /// Whether the package at `caller` [`grants`] sight of the one at `target`.
    pub(crate) fn granted(&self, caller: usize, target: usize) -> bool {
        let cell = &self.grants[caller * self.records.len() + target];
        match cell.load(Ordering::Relaxed) {
            UNKNOWN => {
                #[cfg(test)]
                self.computed.fetch_add(1, Ordering::Relaxed);
                let yes = grants(&self.records[caller], &self.records[target]);
                cell.store(if yes { YES } else { NO }, Ordering::Relaxed);
                yes
            }
            known => known == YES,
        }
    }

    /// How often [`grants`] ran for this list.
    #[cfg(test)]
    pub(crate) fn computed(&self) -> usize {
        self.computed.load(Ordering::Relaxed)
    }
}
