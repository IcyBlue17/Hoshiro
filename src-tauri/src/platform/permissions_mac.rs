//! macOS permission checks and prompts (microphone, Accessibility, Input Monitoring).

use super::PermissionState;
use crate::platform::mac::*;
use block2::RcBlock;
use core_foundation::base::TCFType;
use core_foundation::boolean::CFBoolean;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::CFString;
use objc2::msg_send;
use objc2::runtime::{AnyClass, Bool};
use objc2_app_kit::NSRunningApplication;
use objc2_foundation::NSString;
use std::sync::atomic::{AtomicBool, Ordering};

#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
}

// Accessibility / Input Monitoring have no "not determined" API: remember whether we ever asked.
static ASKED_AX: AtomicBool = AtomicBool::new(false);
static ASKED_IM: AtomicBool = AtomicBool::new(false);

fn capture_device_class() -> Option<&'static AnyClass> {
    AnyClass::get(c"AVCaptureDevice")
}

pub fn microphone() -> PermissionState {
    let Some(cls) = capture_device_class() else {
        return PermissionState::NotDetermined;
    };
    let media = NSString::from_str("soun"); // AVMediaTypeAudio
    let status: isize = unsafe { msg_send![cls, authorizationStatusForMediaType: &*media] };
    match status {
        3 => PermissionState::Granted,
        1 | 2 => PermissionState::Denied, // restricted / denied
        _ => PermissionState::NotDetermined,
    }
}

pub fn request_microphone() {
    let Some(cls) = capture_device_class() else {
        return;
    };
    let media = NSString::from_str("soun");
    let handler = RcBlock::new(|granted: Bool| {
        log::info!(
            "microphone access {}",
            if granted.as_bool() { "granted" } else { "denied" }
        );
    });
    unsafe {
        let _: () = msg_send![cls, requestAccessForMediaType: &*media, completionHandler: &*handler];
    }
}

pub fn accessibility() -> PermissionState {
    if unsafe { AXIsProcessTrusted() } {
        PermissionState::Granted
    } else if ASKED_AX.load(Ordering::Relaxed) {
        PermissionState::Denied
    } else {
        PermissionState::NotDetermined
    }
}

pub fn request_accessibility() {
    ASKED_AX.store(true, Ordering::Relaxed);
    unsafe {
        let key = CFString::wrap_under_get_rule(kAXTrustedCheckOptionPrompt as _);
        let opts = CFDictionary::from_CFType_pairs(&[(key, CFBoolean::true_value())]);
        AXIsProcessTrustedWithOptions(opts.as_concrete_TypeRef() as *const _);
    }
}

pub fn input_monitoring() -> PermissionState {
    if unsafe { CGPreflightListenEventAccess() } {
        PermissionState::Granted
    } else if ASKED_IM.load(Ordering::Relaxed) {
        PermissionState::Denied
    } else {
        PermissionState::NotDetermined
    }
}

pub fn request_input_monitoring() {
    ASKED_IM.store(true, Ordering::Relaxed);
    unsafe { CGRequestListenEventAccess() };
}

pub fn running_pids(bundle_id: &str) -> Vec<i32> {
    let id = NSString::from_str(bundle_id);
    NSRunningApplication::runningApplicationsWithBundleIdentifier(&id)
        .iter()
        .map(|a| a.processIdentifier())
        .collect()
}

pub fn terminate_app(bundle_id: &str) -> bool {
    let id = NSString::from_str(bundle_id);
    let apps = NSRunningApplication::runningApplicationsWithBundleIdentifier(&id);
    let mut any = false;
    for app in apps.iter() {
        any |= app.terminate();
    }
    any
}
