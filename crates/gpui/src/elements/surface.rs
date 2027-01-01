use crate::{
    App, Bounds, Element, ElementId, GlobalElementId, InspectorElementId, LayoutId, ObjectFit,
    Pixels, Style, StyleRefinement, Styled, Window,
};
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_foundation::CFRetained;
#[cfg(any(target_os = "macos", target_os = "ios"))]
use objc2_core_video::{CVPixelBuffer, CVPixelBufferGetHeight, CVPixelBufferGetWidth};
use refineable::Refineable;

/// A source of a surface's content.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SurfaceSource {
    /// A CoreVideo image buffer
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    Surface(CFRetained<CVPixelBuffer>),
    /// A frame in Linux dma-bufs
    #[cfg(any(target_os = "linux", target_os = "freebsd"))]
    DmaBuf(std::sync::Arc<crate::DmaBufFrame>),
    /// A frame in an Android hardware buffer
    #[cfg(target_os = "android")]
    HardwareBuffer(std::sync::Arc<crate::HardwareBufferFrame>),
    /// A frame in a shared Direct3D 11 texture
    #[cfg(target_os = "windows")]
    D3d11(std::sync::Arc<crate::D3d11Frame>),
}

#[cfg(target_os = "windows")]
impl From<std::sync::Arc<crate::D3d11Frame>> for SurfaceSource {
    fn from(value: std::sync::Arc<crate::D3d11Frame>) -> Self {
        SurfaceSource::D3d11(value)
    }
}

#[cfg(target_os = "android")]
impl From<std::sync::Arc<crate::HardwareBufferFrame>> for SurfaceSource {
    fn from(value: std::sync::Arc<crate::HardwareBufferFrame>) -> Self {
        SurfaceSource::HardwareBuffer(value)
    }
}

#[cfg(any(target_os = "linux", target_os = "freebsd"))]
impl From<std::sync::Arc<crate::DmaBufFrame>> for SurfaceSource {
    fn from(value: std::sync::Arc<crate::DmaBufFrame>) -> Self {
        SurfaceSource::DmaBuf(value)
    }
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl From<CFRetained<CVPixelBuffer>> for SurfaceSource {
    fn from(value: CFRetained<CVPixelBuffer>) -> Self {
        SurfaceSource::Surface(value)
    }
}

/// A surface element.
pub struct Surface {
    source: SurfaceSource,
    object_fit: ObjectFit,
    style: StyleRefinement,
}

/// Create a new surface element.
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "freebsd",
    target_os = "android",
    target_os = "windows"
))]
pub fn surface(source: impl Into<SurfaceSource>) -> Surface {
    Surface {
        source: source.into(),
        object_fit: ObjectFit::Contain,
        style: Default::default(),
    }
}

impl Surface {
    /// Set the object fit for the image.
    pub fn object_fit(mut self, object_fit: ObjectFit) -> Self {
        self.object_fit = object_fit;
        self
    }
}

impl Element for Surface {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.refine(&self.style);
        let layout_id = window.request_layout(style, [], cx);
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
    }

    fn paint(
        &mut self,
        _global_id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        #[cfg_attr(
            not(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "android",
                target_os = "windows"
            )),
            allow(unused_variables)
        )]
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        _: &mut Self::PrepaintState,
        #[cfg_attr(
            not(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "android",
                target_os = "windows"
            )),
            allow(unused_variables)
        )]
        window: &mut Window,
        _: &mut App,
    ) {
        match &self.source {
            #[cfg(any(target_os = "macos", target_os = "ios"))]
            SurfaceSource::Surface(surface) => {
                let size = crate::size(
                    CVPixelBufferGetWidth(surface).into(),
                    CVPixelBufferGetHeight(surface).into(),
                );
                let new_bounds = self.object_fit.get_bounds(bounds, size);
                // TODO: Add support for corner_radii
                window.paint_surface(new_bounds, surface.clone());
            }
            #[cfg(any(target_os = "linux", target_os = "freebsd"))]
            SurfaceSource::DmaBuf(frame) => {
                let new_bounds = self.object_fit.get_bounds(bounds, frame.size);
                window.paint_surface(new_bounds, frame.clone());
            }
            #[cfg(target_os = "android")]
            SurfaceSource::HardwareBuffer(frame) => {
                let new_bounds = self.object_fit.get_bounds(bounds, frame.size);
                window.paint_surface(new_bounds, frame.clone());
            }
            #[cfg(target_os = "windows")]
            SurfaceSource::D3d11(frame) => {
                let new_bounds = self.object_fit.get_bounds(bounds, frame.size);
                window.paint_surface(new_bounds, frame.clone());
            }
            #[allow(unreachable_patterns)]
            _ => {}
        }
    }
}

impl Styled for Surface {
    fn style(&mut self) -> &mut StyleRefinement {
        &mut self.style
    }
}
