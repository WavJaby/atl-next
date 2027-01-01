// SPDX-License-Identifier: AGPL-3.0-or-later
//! Hand-written codecs, one file per Java class at its Java path: the converter's generated parcelables.rs re-exports each instead of an opaque type (bp2ninja aidlcrates.go).
//! Modules keep the Java class names, so `codecs::<java path>::<Name>::<Name>` is derived from the class alone.
#![allow(non_snake_case)]

pub mod android {
    pub mod accounts {
        pub mod Account;
        pub mod AuthenticatorDescription;
    }
    pub mod app {
        pub mod ActivityManager_MemoryInfo;
        pub mod ActivityManager_PendingIntentInfo;
        pub mod ActivityManager_RecentTaskInfo;
        pub mod ActivityManager_RunningAppProcessInfo;
        pub mod ActivityManager_RunningTaskInfo;
        pub mod ActivityManager_TaskDescription;
        pub mod ApplicationErrorReport_ParcelableCrashInfo;
        pub mod ContentProviderHolder;
        pub mod Notification;
        pub mod NotificationChannel;
        pub mod NotificationChannelGroup;
        pub mod PendingIntent;
        pub mod ServiceStartArgs;
        pub mod SyncNotedAppOp;
        pub mod time {
            pub mod TimeCapabilitiesAndConfig;
            pub mod TimeZoneCapabilitiesAndConfig;
        }
        pub mod usage {
            pub mod StorageStats;
            pub mod UsageEvents;
            pub mod UsageEventsQuery;
        }
        pub mod job {
            pub mod JobInfo;
            pub mod JobParameters;
            pub mod JobWorkItem;
        }
        pub mod servertransaction {
            pub mod ClientTransaction;
        }
    }
    pub mod content {
        pub mod AttributionSource;
        pub mod ComponentName;
        pub mod Intent;
        pub mod IntentFilter;
        pub mod IntentSender;
        pub mod pm {
            pub mod ActivityInfo;
            pub mod ApplicationInfo;
            pub mod Checksum;
            pub mod ConfigurationInfo;
            pub mod FeatureInfo;
            pub mod InstallSourceInfo;
            pub mod InstrumentationInfo;
            pub mod PackageInfo;
            pub mod PackageInstaller_SessionInfo;
            pub mod PackageInstaller_SessionParams;
            pub mod PackageManager_ComponentEnabledSetting;
            pub mod PackageManager_Property;
            pub mod ParceledListSlice;
            pub mod PermissionInfo;
            pub mod ProviderInfo;
            pub mod ProviderInfoList;
            pub mod ResolveInfo;
            pub mod ServiceInfo;
            pub mod ShortcutInfo;
            pub mod UserInfo;
            pub mod verify {
                pub mod domain {
                    pub mod DomainOwner;
                    pub mod DomainSet;
                    pub mod DomainVerificationInfo;
                    pub mod DomainVerificationUserState;
                }
            }
        }
        pub mod res {
            pub mod CompatibilityInfo;
            pub mod Configuration;
        }
        pub mod SyncAdapterType;
        pub mod SyncRequest;
    }
    pub mod credentials {
        pub mod ClearCredentialStateRequest;
        pub mod CreateCredentialRequest;
        pub mod GetCredentialRequest;
        pub mod PrepareGetCredentialResponseInternal;
        pub mod RegisterCredentialDescriptionRequest;
        pub mod UnregisterCredentialDescriptionRequest;
    }
    pub mod graphics {
        pub mod Point;
        pub mod Rect;
        pub mod Region;
        pub mod drawable {
            pub mod Icon;
        }
    }
    pub mod location {
        pub mod GnssCapabilities;
        pub mod LastLocationRequest;
        pub mod provider {
            pub mod ProviderProperties;
        }
    }
    pub mod hardware {
        pub mod OverlayProperties;
        pub mod display {
            pub mod WifiDisplayStatus;
        }
    }
    pub mod media {
        pub mod AudioAttributes;
        pub mod AudioDeviceAttributes;
        pub mod MediaMetadata;
        pub mod MediaRoute2Info;
        pub mod PlayerBase_PlayerIdCard;
        pub mod Rating;
        pub mod RouteDiscoveryPreference;
        pub mod RoutingSessionInfo;
        pub mod VolumeInfo;
        pub mod session {
            pub mod MediaController_PlaybackInfo;
            pub mod MediaSession_QueueItem;
            pub mod MediaSession_Token;
            pub mod PlaybackState;
        }
    }
    pub mod net {
        pub mod LinkProperties;
        pub mod Network;
        pub mod NetworkCapabilities;
        pub mod NetworkInfo;
        pub mod NetworkRequest;
        pub mod NetworkStats;
        pub mod NetworkStatsHistory;
        pub mod NetworkTemplate;
        pub mod ProxyInfo;
        pub mod Uri;
        pub mod wifi {
            pub mod WifiInfo;
        }
    }
    pub mod os {
        pub mod BatteryProperty;
        pub mod Bundle;
        pub mod LocaleList;
        pub mod Message;
        pub mod Messenger;
        pub mod ResultReceiver;
        pub mod UserHandle;
        pub mod VibrationEffect;
        pub mod WorkSource;
        pub mod health {
            pub mod HealthStatsParceler;
        }
        pub mod storage {
            pub mod StorageVolume;
            pub mod VolumeInfo;
        }
    }
    pub mod safetycenter {
        pub mod SafetyCenterData;
        pub mod SafetyEvent;
        pub mod SafetySourceErrorDetails;
    }
    pub mod util {
        pub mod MergedConfiguration;
    }
    pub mod view {
        pub mod DisplayInfo;
        pub mod InputChannel;
        pub mod InputDevice;
        pub mod InsetsSourceControl_Array;
        pub mod InsetsState;
        pub mod KeyEvent;
        pub mod PointerIcon;
        pub mod inputmethod {
            pub mod EditorInfo;
            pub mod ImeTracker_Token;
            pub mod InputBinding;
            pub mod SurroundingText;
        }
        pub mod SurfaceControl;
        pub mod SurfaceControl_Transaction;
        pub mod WindowManager_LayoutParams;
        pub mod WindowRelayoutResult;
    }
    pub mod webkit {
        pub mod WebViewProviderResponse;
    }
    pub mod window {
        pub mod ClientWindowFrames;
        pub mod ImeOnBackInvokedDispatcher;
        pub mod OnBackInvokedCallbackInfo;
        pub mod SizeConfigurationBuckets;
    }
}

pub mod java {
    pub mod io {
        pub mod FileDescriptor;
    }
    pub mod lang {
        pub mod CharSequence;
    }
    pub mod util {
        pub mod List;
        pub mod Map;
        pub mod TypedMap;
    }
}

pub mod com {
    pub mod android {
        pub mod internal {
            pub mod app {
                pub mod MessageSamplingConfig;
            }
            pub mod infra {
                pub mod AndroidFuture;
            }
            pub mod inputmethod {
                pub mod InputBindResult;
                pub mod InputConnectionCommandHeader;
                pub mod InputMethodInfoSafeList;
            }
        }
    }
}
