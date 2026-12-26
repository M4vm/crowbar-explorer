//! Being told that a disk is about to be removed ("Safely remove"): Windows
//! refuses that while anyone has the volume open.

/// What Windows says about removing a disk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(windows), allow(dead_code))]
pub enum Removal {
    /// It is to be removed: everything open on it must be closed before this
    /// returns.
    Asked,
    /// It stays after all (someone else has it open).
    Refused,
    /// It is gone; perhaps without having been asked for.
    Gone,
}

#[cfg(windows)]
pub use imp::Watch;

#[cfg(windows)]
mod imp {
    use super::Removal;
    use crate::win::{open_volume_for, Owned};
    use std::ffi::c_void;
    use std::io;
    use std::sync::{Mutex, PoisonError};
    use windows::Win32::Devices::DeviceAndDriverInstallation::{
        CM_Register_Notification, CM_Unregister_Notification, CM_NOTIFY_ACTION,
        CM_NOTIFY_ACTION_DEVICEQUERYREMOVE, CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED,
        CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE, CM_NOTIFY_ACTION_DEVICEREMOVEPENDING,
        CM_NOTIFY_EVENT_DATA, CM_NOTIFY_FILTER, CM_NOTIFY_FILTER_0, CM_NOTIFY_FILTER_0_1,
        CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE, CR_SUCCESS, HCMNOTIFICATION,
    };
    use windows::Win32::Foundation::ERROR_SUCCESS;

    struct Context {
        /// Open only to say which disk; closed with the others.
        volume: Mutex<Option<Owned>>,
        tell: Box<dyn Fn(Removal) + Send + Sync>,
    }

    // SAFETY: the handle is only closed, which any thread may do, and only
    // through the mutex; `tell` is Send and Sync itself.
    unsafe impl Send for Context {}
    // SAFETY: as above.
    unsafe impl Sync for Context {}

    /// Tells about the disk of one volume until dropped. Dropping waits for a
    /// `tell` that is running: never drop it while that waits for this thread.
    pub struct Watch {
        registration: HCMNOTIFICATION,
        context: *mut Context,
    }

    impl Watch {
        /// `tell` runs on a thread of Windows'.
        pub fn new(root: &str, tell: Box<dyn Fn(Removal) + Send + Sync>) -> io::Result<Self> {
            // Neither read nor written: only asked about.
            let volume = open_volume_for(root, 0, false)?;
            let filter = CM_NOTIFY_FILTER {
                cbSize: size_of::<CM_NOTIFY_FILTER>() as u32,
                FilterType: CM_NOTIFY_FILTER_TYPE_DEVICEHANDLE,
                u: CM_NOTIFY_FILTER_0 {
                    DeviceHandle: CM_NOTIFY_FILTER_0_1 { hTarget: volume.0 },
                },
                ..Default::default()
            };
            let context = Box::into_raw(Box::new(Context {
                volume: Mutex::new(Some(volume)),
                tell,
            }));
            let mut registration = HCMNOTIFICATION::default();
            // SAFETY: the filter outlives the call and its handle is open;
            // `context` stays valid until the registration has ended (Drop),
            // or is freed below when there is none.
            let result = unsafe {
                CM_Register_Notification(
                    &filter,
                    Some(context as *const c_void),
                    Some(on_event),
                    &mut registration,
                )
            };
            if result != CR_SUCCESS {
                // SAFETY: from into_raw above; Windows did not take it.
                drop(unsafe { Box::from_raw(context) });
                return Err(io::Error::other(format!(
                    "no notice of the disk's removal (error {})",
                    result.0
                )));
            }
            Ok(Self {
                registration,
                context,
            })
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: registered in `new` and ended once, here, not in the
            // callback. It waits for callbacks that are running.
            let ended = unsafe { CM_Unregister_Notification(self.registration) };
            if ended == CR_SUCCESS {
                // SAFETY: from into_raw in `new`; nobody calls back any more.
                drop(unsafe { Box::from_raw(self.context) });
            }
        }
    }

    unsafe extern "system" fn on_event(
        _registration: HCMNOTIFICATION,
        context: *const c_void,
        action: CM_NOTIFY_ACTION,
        _data: *const CM_NOTIFY_EVENT_DATA,
        _size: u32,
    ) -> u32 {
        // SAFETY: the context given in `new`, freed only after the
        // registration has ended.
        let context = unsafe { &*(context as *const Context) };
        let what = match action {
            CM_NOTIFY_ACTION_DEVICEQUERYREMOVE => Removal::Asked,
            CM_NOTIFY_ACTION_DEVICEQUERYREMOVEFAILED => Removal::Refused,
            CM_NOTIFY_ACTION_DEVICEREMOVEPENDING | CM_NOTIFY_ACTION_DEVICEREMOVECOMPLETE => {
                Removal::Gone
            }
            _ => return ERROR_SUCCESS.0,
        };
        if what != Removal::Refused {
            let mut volume = context
                .volume
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *volume = None;
        }
        (context.tell)(what);
        // Never a veto: whatever is still open refuses by itself.
        ERROR_SUCCESS.0
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// Needs no administrator: the volume is not read.
        #[test]
        fn the_system_drive_can_be_watched() {
            let system = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
            let watch = Watch::new(&format!(r"{system}\"), Box::new(|_| {})).unwrap();
            drop(watch);
        }
    }
}
