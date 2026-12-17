// SPDX-License-Identifier: AGPL-3.0-or-later
//! android.os.WorkSource (os/WorkSource.java writeToParcel :1162 / WorkSource(Parcel) :125) and its nested WorkChain (writeToParcel :1090 / WorkChain(Parcel) :976).
//! WorkSource: mNum, mUids (int[], createIntArray null -> empty), mNames (String[] or null), the chain count (-1 = mChains null) and, for a count >= 0, writeParcelableList: the count again, then each chain as a class name (String16) + WorkChain.
//! A second count that differs from the first is never written by Java and is refused.
//! WorkChain: mSize, mUids (int[]), mTags (String[]). Arrays are kept as sent (mUids may be longer than mNum); a null chain element is never written by Java and is refused.

use crate::parcel::*;
use crate::parts::*;

/// Java class name writeParcelable puts before each chain.
const WORK_CHAIN: &str = "android.os.WorkSource$WorkChain";

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkChain {
    pub size: i32,
    pub uids: Option<Vec<i32>>,
    pub tags: Option<Vec<Option<String>>>,
}

impl Part for WorkChain {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.size)?;
        w_i32_array(p, &self.uids)?;
        w_str16_array(p, &self.tags)
    }

    fn read(p: &In<'_>) -> Result<Self> {
        Ok(WorkChain {
            size: r_i32(p)?,
            uids: r_i32_array(p)?,
            tags: r_str16_array(p)?,
        })
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct WorkSource {
    pub num: i32,
    pub uids: Vec<i32>,
    pub names: Option<Vec<Option<String>>>,
    pub chains: Option<Vec<WorkChain>>,
}

impl WorkSource {
    /// WorkSource.isEmpty: no uid and no chain.
    pub fn is_empty(&self) -> bool {
        self.num == 0 && self.chains.as_ref().is_none_or(Vec::is_empty)
    }
}

impl Part for WorkSource {
    fn write(&self, p: &mut In<'_>) -> Result<()> {
        w_i32(p, self.num)?;
        w_i32_array(p, &Some(self.uids.clone()))?;
        w_str16_array(p, &self.names)?;
        match &self.chains {
            None => w_i32(p, -1),
            Some(chains) => {
                w_i32(p, len_i32(chains.len())?)?;
                w_i32(p, len_i32(chains.len())?)?;
                chains.iter().try_for_each(|c| {
                    w_class(p, Some(WORK_CHAIN))?;
                    c.write(p)
                })
            }
        }
    }

    fn read(p: &In<'_>) -> Result<Self> {
        let num = r_i32(p)?;
        let uids = r_i32_array(p)?.unwrap_or_default();
        let names = r_str16_array(p)?;
        let count = r_i32(p)?;
        let chains = if count < 0 {
            None
        } else {
            if r_i32(p)? != count {
                return Err(crate::refuse("android.os.WorkSource.mChains (list count)"));
            }
            let mut chains = Vec::new();
            for _ in 0..count {
                r_class(
                    p,
                    WORK_CHAIN,
                    "android.os.WorkSource.mChains (element class)",
                )?
                .ok_or_else(|| crate::refuse("android.os.WorkSource.mChains (null element)"))?;
                chains.push(WorkChain::read(p)?);
            }
            Some(chains)
        };
        Ok(WorkSource {
            num,
            uids,
            names,
            chains,
        })
    }
}

crate::codec!(WorkSource);
