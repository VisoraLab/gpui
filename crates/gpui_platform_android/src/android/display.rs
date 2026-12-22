//! The device's screen. Android shows an activity on one display at a time.

use anyhow::Result;
use gpui::{Bounds, DisplayId, Pixels, PlatformDisplay, Size, px};
use uuid::Uuid;

/// The screen, in logical pixels, as the activity's configuration describes it.
#[derive(Debug)]
pub(crate) struct AndroidDisplay {
    size: Size<Pixels>,
}

impl AndroidDisplay {
    pub(crate) fn new(app: &android_activity::AndroidApp) -> Self {
        let config = app.config();
        let width = config.screen_width_dp().unwrap_or(0);
        let height = config.screen_height_dp().unwrap_or(0);
        Self {
            size: Size::new(px(width as f32), px(height as f32)),
        }
    }
}

impl PlatformDisplay for AndroidDisplay {
    fn id(&self) -> DisplayId {
        DisplayId::new(0)
    }

    fn uuid(&self) -> Result<Uuid> {
        Ok(Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            b"android-default-display",
        ))
    }

    fn bounds(&self) -> Bounds<Pixels> {
        Bounds::new(Default::default(), self.size)
    }

    fn refresh_interval(&self) -> Option<std::time::Duration> {
        // Frames follow the choreographer, whatever the refresh rate.
        None
    }
}
