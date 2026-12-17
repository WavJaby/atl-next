// SPDX-License-Identifier: AGPL-3.0-or-later
//! libbinder Parcel <-> the core's `WireParcel`, through libbinder_rs's safe accessors only (patches/aosp/frameworks/native: `Parcel::data_with_objects`).
//! In: the data with the binder objects renamed to keys ([`read_parcel`]; [`atl_libgui_parcel::wire`] for the byte work). Out: a `WireParcel`'s words written after the interface token `prepare_transact` already wrote,
//! each binder object as the real binder its key stands for ([`write_body`]). File descriptors are taken in (duplicated, kept by the compositor); none goes out yet (a callback never carries one without buffers).

use std::collections::HashMap;
use std::os::fd::{AsRawFd, OwnedFd};
use std::sync::Arc;

use atl_libgui_parcel::parcel::{BINDER_TYPE_BINDER, FLAT_OBJECT_SIZE, WireParcel};
use atl_parcelables::java::io::FileDescriptor;
use binder::binder_impl::{BorrowedParcel, Parcel};
use binder::{SpIBinder, StatusCode, WpIBinder};

use crate::objects::ObjectMap;
use atl_libgui_parcel::wire::{ObjectKind, kind_at, scan_objects, set_binder_key, set_fd_number};

/// The key that names `binder` in the core: its existing key, else a new one, the binder kept in `foreign` (see [`read_parcel`]).
pub fn binder_key(
    mut binder: SpIBinder,
    objects: &mut ObjectMap<WpIBinder>,
    foreign: &mut HashMap<u64, SpIBinder>,
) -> u64 {
    let weak = binder.downgrade();
    match objects.find(&weak) {
        Some(key) => key,
        None => {
            let key = objects.key_for(&weak);
            foreign.insert(key, binder);
            key
        }
    }
}

/// The fd object at `offset` of `bytes` renamed to `fd`'s number, which `fds` keeps (see [`read_parcel`]).
pub fn take_fd(
    bytes: &mut [u8],
    offset: usize,
    fd: Arc<OwnedFd>,
    fds: &mut HashMap<i32, Arc<OwnedFd>>,
) {
    let number = fd.as_raw_fd();
    set_fd_number(bytes, offset, number);
    fds.insert(number, fd);
}

/// `data` as a `WireParcel` from its start (whatever the read position), the binder objects named by `objects`' keys (a binder not met before gets the next key).
/// A binder met for the first time is a client's own (a listener: libgui's TransactionCompletedListener), not one of the compositor's (a layer handle is known from its creation): it is kept in `foreign`,
/// strongly, because libbinder_rs wraps a binder it did not create in an object that dies with its last reference, and the weak reference in `objects` would die with it.
/// Each file descriptor object is duplicated into `fds` (libbinder closes the Parcel's own when the call returns, and the core keeps what it is given: a release channel, later a buffer's fences) and the object
/// renamed to the duplicate's number, which is the key of `fds`. `fds` keeps them until the compositor stops: the core has no event for "no longer referenced" yet (see `Composer::stop`).
/// The read position is restored.
pub fn read_parcel(
    data: &BorrowedParcel<'_>,
    objects: &mut ObjectMap<WpIBinder>,
    foreign: &mut HashMap<u64, SpIBinder>,
    fds: &mut HashMap<i32, Arc<OwnedFd>>,
) -> Result<WireParcel, StatusCode> {
    let (mut bytes, count) = data.data_with_objects();
    let offsets = scan_objects(&bytes, count).map_err(|_| StatusCode::BAD_VALUE)?;
    let saved = data.get_data_position();
    let renamed = (|| {
        for &offset in &offsets {
            data.set_data_position_checked(
                i32::try_from(offset).map_err(|_| StatusCode::BAD_VALUE)?,
            )?;
            if kind_at(&bytes, offset) == ObjectKind::Fd {
                let fd = data
                    .read::<FileDescriptor>()?
                    .fd
                    .ok_or(StatusCode::BAD_VALUE)?;
                take_fd(&mut bytes, offset, fd, fds);
                continue;
            }
            let binder: SpIBinder = data.read()?;
            set_binder_key(&mut bytes, offset, binder_key(binder, objects, foreign));
        }
        Ok(())
    })();
    data.set_data_position_checked(saved)?;
    renamed?;
    WireParcel::from_wire(bytes, offsets).map_err(|_| StatusCode::BAD_VALUE)
}

/// Writes `wire` from byte `skip` on (past the interface token the transaction's parcel already holds) into `parcel`: words as int32s, each binder object (its 24 bytes and the stability word
/// that follows) as `resolve(key)`'s binder, each file descriptor object (24 bytes, no stability word) as a dup of `resolve_fd(number)`. `DEAD_OBJECT` when a binder key resolves to nothing, `BAD_VALUE` for a descriptor the core does not hold.
pub fn write_body(
    parcel: &mut Parcel,
    wire: &WireParcel,
    skip: usize,
    resolve: &dyn Fn(u64) -> Option<SpIBinder>,
    resolve_fd: &dyn Fn(i32) -> Option<OwnedFd>,
) -> Result<(), StatusCode> {
    let data = wire.data();
    let mut objects = wire.objects().iter().copied().peekable();
    let mut at = skip;
    while at < data.len() {
        while objects.next_if(|&o| o < at).is_some() {}
        if objects.next_if(|&o| o == at).is_some() {
            if kind_at(data, at) == ObjectKind::Fd {
                // `binder` holds the descriptor number (wire::set_fd_number); java.io.FileDescriptor writes the object the way libbinder does for a dup
                let number = u64::from_le_bytes(
                    data[at + 8..at + 16]
                        .try_into()
                        .map_err(|_| StatusCode::BAD_VALUE)?,
                ) as u32 as i32;
                let fd = resolve_fd(number).ok_or(StatusCode::BAD_VALUE)?;
                parcel.write(&FileDescriptor::new(fd))?;
                at += FLAT_OBJECT_SIZE;
                continue;
            }
            let key = u64::from_le_bytes(
                data[at + 16..at + 24]
                    .try_into()
                    .map_err(|_| StatusCode::BAD_VALUE)?,
            );
            debug_assert_eq!(
                u32::from_le_bytes([data[at], data[at + 1], data[at + 2], data[at + 3]]),
                BINDER_TYPE_BINDER
            );
            parcel.write(&resolve(key).ok_or(StatusCode::DEAD_OBJECT)?)?;
            // the object and its stability word
            at += FLAT_OBJECT_SIZE + 4;
        } else {
            let word = data
                .get(at..at + 4)
                .ok_or(StatusCode::BAD_VALUE)?
                .try_into()
                .map_err(|_| StatusCode::BAD_VALUE)?;
            parcel.write(&i32::from_le_bytes(word))?;
            at += 4;
        }
    }
    Ok(())
}
