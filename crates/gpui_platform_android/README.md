# gpui_platform_android

The Android platform backend for GPUI, on `android-activity` with `GameActivity`.

The application defines `android_main`, which `android-activity` calls on its own thread, and
runs GPUI from there:

```rust,ignore
#[unsafe(no_mangle)]
fn android_main(app: gpui_platform_android::AndroidApp) {
    gpui_platform::android(app).run(|cx| { /* open a window */ });
}
```

Its Java activity extends `com.google.androidgamesdk.GameActivity`
(`androidx.games:games-activity` 4.x), without the prefab C++ glue.

Rendering goes through `gpui_renderer_wgpu` (Vulkan, or GLES), text through `CosmicTextSystem`
with the fonts of `/system/fonts`. There is one window, the activity's, and touches reach GPUI
as raw touch events. Not done yet: text input, clipboard, file pickers, credentials.
