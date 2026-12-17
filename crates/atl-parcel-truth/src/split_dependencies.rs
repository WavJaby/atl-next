// SPDX-License-Identifier: AGPL-3.0-or-later
//! `splitDependencies` (SparseArray<int[]>) in ApplicationInfo and InstrumentationInfo: the installer's Package frame of an isolated-splits package (gms) carries it, and a codec that refuses it fails the install (INSTALL_FAILED_INVALID_APK, `refused-parcel`).
//! Expected words come from AOSP's writers (Parcel.writeSparseArray, writeValue(int[]) = VAL_INTARRAY 18 then writeIntArray) and SplitDependencyLoader.createDependenciesFromPackage (base -> {-1}, split n -> {parent}), never from the codec.
//! The byte-for-byte check against Java's own Parcelables is `xtask test parcel` (ParcelTruth.java); these run under the converter and need no ART. Test-only.

use atl_parcelables::android::content::pm::{ApplicationInfo, InstrumentationInfo};
use atl_parcelables::parcel::{In, r_i32, w_i32};
use atl_parcelables::parts::{Part, r_sparse_int_arrays, w_sparse_int_arrays};
use binder::binder_impl::Parcel;

/// The parcel's int32 words from the start.
fn words(parcel: &mut Parcel) -> Vec<i32> {
    let p = parcel.borrowed();
    let n = p.get_data_size() / 4;
    p.set_data_position_checked(0).expect("rewind");
    (0..n).map(|_| r_i32(&p).expect("word")).collect()
}

fn rewound(parcel: &mut Parcel) -> In<'_> {
    let p = parcel.borrowed();
    p.set_data_position_checked(0).expect("rewind");
    p
}

/// The base plus two splits that load on it: count, then per entry the key, VAL_INTARRAY, the int count and the ints.
#[test]
fn split_dependencies_are_a_sparse_array_of_int_arrays() {
    let deps = vec![(0, vec![-1]), (1, vec![0]), (2, vec![0])];
    let mut parcel = Parcel::new();
    w_sparse_int_arrays(&mut parcel.borrowed(), &deps).expect("write");
    assert_eq!(
        words(&mut parcel),
        [3, 0, 18, 1, -1, 1, 18, 1, 0, 2, 18, 1, 0]
    );
    let p = rewound(&mut parcel);
    assert_eq!(r_sparse_int_arrays(&p, "deps").expect("read"), deps);
}

/// Empty is null on the wire (-1, writeSparseArray(null)); a size-0 array (count 0) reads as empty too.
#[test]
fn no_split_dependencies_are_null() {
    let mut parcel = Parcel::new();
    w_sparse_int_arrays(&mut parcel.borrowed(), &[]).expect("write");
    assert_eq!(words(&mut parcel), [-1]);
    for wire in [-1, 0] {
        let mut parcel = Parcel::new();
        w_i32(&mut parcel.borrowed(), wire).expect("write");
        let p = rewound(&mut parcel);
        assert_eq!(r_sparse_int_arrays(&p, "deps"), Ok(vec![]));
    }
}

/// A value that is not an int[] (VAL_BOOLEAN 9 here) or a null int[] (count -1) is refused, never skipped.
#[test]
fn other_values_are_refused() {
    for wire in [[1, 3, 9, 1], [1, 3, 18, -1]] {
        let mut parcel = Parcel::new();
        for w in wire {
            w_i32(&mut parcel.borrowed(), w).expect("write");
        }
        let p = rewound(&mut parcel);
        assert_eq!(
            r_sparse_int_arrays(&p, "deps"),
            Err(atl_parcelables::refuse("deps")),
            "{wire:?}"
        );
    }
}

/// Both codecs carry the dependencies through a write and a read, and the parcel holds nothing else after them.
#[test]
fn package_infos_carry_split_dependencies() {
    let deps = vec![(0, vec![-1]), (1, vec![0])];
    let app = ApplicationInfo {
        split_dependencies: deps.clone(),
        ..ApplicationInfo::default()
    };
    let mut parcel = Parcel::new();
    app.write(&mut parcel.borrowed()).expect("write");
    let p = rewound(&mut parcel);
    assert_eq!(
        ApplicationInfo::read(&p).expect("read").split_dependencies,
        deps
    );
    assert_eq!(p.get_data_position(), p.get_data_size());

    let instrumentation = InstrumentationInfo {
        split_dependencies: deps.clone(),
        ..InstrumentationInfo::default()
    };
    let mut parcel = Parcel::new();
    instrumentation
        .write(&mut parcel.borrowed())
        .expect("write");
    let p = rewound(&mut parcel);
    assert_eq!(
        InstrumentationInfo::read(&p)
            .expect("read")
            .split_dependencies,
        deps
    );
    assert_eq!(p.get_data_position(), p.get_data_size());
}
