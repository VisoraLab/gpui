#![cfg(target_os = "android")]
//! Native Android platform support for GPUI.
//!
//! This crate connects GPUI to an Android activity through `android-activity` and its
//! `GameActivity` glue. It owns the main loop of the `android_main` thread, the activity's
//! window and its GPU surface, which Android destroys whenever the app leaves the screen,
//! system bar insets, lifecycle, and raw touch delivery.

mod android;

pub use android::{AndroidPlatform, BACK_KEY, current_platform, init};
/// The activity given to `android_main`, re-exported so that applications use the same version.
pub use android_activity::{self, AndroidApp};
