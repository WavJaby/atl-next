// SPDX-License-Identifier: AGPL-3.0-or-later
//! The `mount` service (`ServiceManager.getService("mount")`, StorageManager.java:326): ATL's one storage volume, the emulated primary, at [`atl_android_paths::SHARED_STORAGE`].
//! StorageManager.getVolumeList (its PropertyInvalidatedCache query, StorageManager.java:322-331) asks for a user's volumes. ATL has one user, the system user (user.rs): it gets the primary, other users none.
//! StorageManager.getVolumes (VolumeInfo list) is what getUuidForPath searches: the private internal volume and the same primary, as StorageManagerService lists them.
//! The flags (FLAG_FOR_WRITE, FLAG_REAL_STATE, ...) are not modelled: the primary is always mounted and writable. Environment.getExternalDirs builds every external path from these volumes (Environment.java:186-194).
//! Every other method keeps the stub's default body: counted by the reply hook (atl-diag) and answered UNKNOWN_TRANSACTION. Not modelled: the shared storage root, the permission-derived mounts and MediaStore; the broker mounts only each app's own Android/data and Android/obb (atld app_spawn).

use atl_aidl::aidl::android::os::storage::IStorageManager::{
    BnStorageManager, EnforcePermission, IStorageManager,
};
use atl_parcelables::android::os::storage::{StorageVolume, VolumeInfo};
use binder::{BinderFeatures, ExceptionCode, Interface, SpIBinder, Status, ThreadState};

use crate::packages::Permissions;
use std::sync::Arc;

/// VolumeInfo.ID_PRIVATE_INTERNAL.
const PRIVATE_ID: &str = "private";
/// vold's emulated volume of user 0: VolumeInfo.ID_EMULATED_INTERNAL + ";<user>" (VolumeInfo.isPrimaryEmulatedForUser).
const PRIMARY_ID: &str = "emulated;0";
/// IVold.VOLUME_TYPE_PRIVATE / VOLUME_TYPE_EMULATED / VOLUME_STATE_MOUNTED.
const TYPE_PRIVATE: i32 = 1;
const TYPE_EMULATED: i32 = 2;
const VOLUME_MOUNTED: i32 = 2;
/// IVold.MOUNT_FLAG_PRIMARY | MOUNT_FLAG_VISIBLE_FOR_WRITE: what StorageManagerService.onVolumeCreatedLocked sets on the primary.
const PRIMARY_MOUNT_FLAGS: i32 = 1 | 4;
/// UserHandle.USER_NULL: a volume no user mounted.
const USER_NULL: i32 = -10000;
/// R.string.storage_internal (frameworks/base/core/res/res/values/strings.xml:4540).
const PRIMARY_DESCRIPTION: &str = "Internal shared storage";
/// Environment.MEDIA_MOUNTED.
const STATE_MOUNTED: &str = "mounted";
/// UserHandle.USER_SYSTEM: the only user ATL has.
const USER_SYSTEM: i32 = 0;

struct StorageService {
    permissions: Arc<Permissions>,
}

impl Interface for StorageService {}

impl IStorageManager for StorageService {
    /// @EnforcePermission: root / system, or a caller whose install-time grants hold the permissions (Permissions::holds, rule A).
    fn r#enforce_permission(
        &self,
        method: &str,
        permission: EnforcePermission<'_>,
    ) -> binder::Result<()> {
        let (perms, any): (&[&str], bool) = match &permission {
            EnforcePermission::Single(p) => (std::slice::from_ref(p), false),
            EnforcePermission::AllOf(p) => (p, false),
            EnforcePermission::AnyOf(p) => (p, true),
        };
        if self
            .permissions
            .holds(ThreadState::get_calling_uid(), perms, any)
        {
            return Ok(());
        }
        Err(Status::new_exception_str(
            ExceptionCode::SECURITY,
            Some(format!("{method}: caller lacks {permission:?}")),
        ))
    }

    /// StorageManager.getVolumeList (StorageManager.java:330): the volumes of `user_id`; the calling package and the flags are not modelled.
    fn r#getVolumeList(
        &self,
        user_id: i32,
        _calling_package: Option<&str>,
        _flags: i32,
    ) -> binder::Result<Option<Vec<Option<StorageVolume>>>> {
        Ok(Some(volumes(user_id).into_iter().map(Some).collect()))
    }

    /// StorageManager.getUuidForPath and the findVolumeBy* lookups. Every volume for every caller, as StorageManagerService.getVolumes (flags unused there).
    fn r#getVolumes(&self, _flags: i32) -> binder::Result<Option<Vec<Option<VolumeInfo>>>> {
        Ok(Some(volume_infos().into_iter().map(Some).collect()))
    }
}

/// The volumes of `user_id`: the primary for the system user, none for any other.
fn volumes(user_id: i32) -> Vec<StorageVolume> {
    if user_id == USER_SYSTEM {
        vec![primary()]
    } else {
        Vec::new()
    }
}

/// The emulated primary as StorageVolume.Builder.build makes it (StorageVolume.java: the internal path is the path, no FUSE backing `/data/media/<user>` here).
fn primary() -> StorageVolume {
    StorageVolume {
        id: Some(PRIMARY_ID.to_owned()),
        path: atl_android_paths::SHARED_STORAGE.to_owned(),
        internal_path: atl_android_paths::SHARED_STORAGE.to_owned(),
        description: Some(PRIMARY_DESCRIPTION.to_owned()),
        primary: true,
        removable: false,
        emulated: true,
        externally_managed: false,
        allow_mass_storage: false,
        max_file_size: 0,
        owner: Some(USER_SYSTEM),
        // UUID_DEFAULT: the emulated primary of the private internal volume (VolumeInfo.buildStorageVolume)
        uuid: Some(None),
        fs_uuid: None,
        state: Some(STATE_MOUNTED.to_owned()),
    }
}

/// StorageManagerService's list on a device without adoptable or removable storage: the private internal volume (addInternalVolumeLocked) and vold's emulated volume of user 0 on it.
/// Both have no fsUuid: StorageManager.convert(null) = UUID_DEFAULT. The emulated path is the parent of the user's root (VolumeInfo.getPathForUser appends the user).
fn volume_infos() -> [VolumeInfo; 2] {
    let (emulated_root, _user) = atl_android_paths::SHARED_STORAGE
        .rsplit_once('/')
        .expect("SHARED_STORAGE is <emulated root>/<user>");
    let private = VolumeInfo {
        id: Some(PRIVATE_ID.to_owned()),
        r#type: TYPE_PRIVATE,
        mount_user_id: USER_NULL,
        state: VOLUME_MOUNTED,
        path: Some(atl_android_paths::DATA.to_owned()),
        ..VolumeInfo::default()
    };
    let emulated = VolumeInfo {
        id: Some(PRIMARY_ID.to_owned()),
        r#type: TYPE_EMULATED,
        mount_flags: PRIMARY_MOUNT_FLAGS,
        mount_user_id: USER_SYSTEM,
        state: VOLUME_MOUNTED,
        path: Some(emulated_root.to_owned()),
        internal_path: Some(emulated_root.to_owned()),
        ..VolumeInfo::default()
    };
    [private, emulated]
}

/// The service's binder, for `addService`.
pub fn new_binder(permissions: Arc<Permissions>) -> SpIBinder {
    BnStorageManager::new_binder(StorageService { permissions }, BinderFeatures::default())
        .as_binder()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn system_user_gets_the_emulated_primary_and_no_other_user_any() {
        let found = volumes(USER_SYSTEM);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, "/storage/emulated/0");
        assert!(found[0].primary && found[0].emulated);
        assert_eq!(found[0].state.as_deref(), Some("mounted"));
        assert_eq!(found[0].uuid, Some(None));
        assert!(volumes(10).is_empty());
    }

    /// getUuidForPath takes a volume whose path contains the file, is not public / stub, and converts its fsUuid (null = UUID_DEFAULT): unanswered, every external path "has no storage device".
    #[test]
    fn get_volumes_lists_the_internal_and_the_emulated_volume() {
        let packages = crate::packages::Packages::new(Vec::new(), Default::default());
        let service = StorageService {
            permissions: Arc::new(Permissions::new(&packages)),
        };
        let found: Vec<VolumeInfo> = service
            .r#getVolumes(0)
            .expect("getVolumes")
            .expect("an array")
            .into_iter()
            .flatten()
            .collect();
        let seen: Vec<_> = found
            .iter()
            .map(|v| {
                (
                    v.id.as_deref(),
                    v.r#type,
                    v.mount_flags,
                    v.mount_user_id,
                    v.path.as_deref(),
                    v.fs_uuid.as_deref(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            [
                (Some("private"), 1, 0, -10000, Some("/data"), None),
                (Some("emulated;0"), 2, 5, 0, Some("/storage/emulated"), None),
            ]
        );
    }
}
