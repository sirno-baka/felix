pub mod input;
pub(crate) mod ati_m6;
pub mod audio;
pub mod framebuffer;
pub(crate) mod intel_gen9;
pub(crate) mod intel_snb;
pub mod keyboard;
pub(crate) mod keyboard_buffer;
pub mod mouse;
pub(crate) mod net;
pub mod pcmcia;
pub mod pic;
pub mod shared_irq;
pub mod usb;
pub mod wm;
pub(crate) mod wm_flags;
// pub mod ramfs;
// fb_console removed — userspace draws into WM surfaces

mod pixel;
