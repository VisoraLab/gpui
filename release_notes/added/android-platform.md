gpui_platform_android: Run GPUI applications on Android, in a `GameActivity` driven by
`android-activity`. Call `gpui_platform::android` with the `AndroidApp` of `android_main`.
Rendering, touch input, insets, lifecycle, the back button and text input with the soft
keyboard work; the clipboard and file pickers don't yet.
