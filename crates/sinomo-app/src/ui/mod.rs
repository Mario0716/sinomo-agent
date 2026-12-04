//! All widgets and per-tab views.

mod chat_render;
mod files_thumbnail;
#[cfg(test)]
mod hover_tests;
mod image_preview;
pub(crate) mod kit;
mod markdown_attachments;
mod module_panels;
mod provider_icons;
mod module_widget;
mod session_panels;
pub(crate) mod status_strip;
mod tool_output;
#[cfg(all(feature="desktop", any(target_os="linux",target_os="windows",target_os="macos")))]
pub(crate) mod reports;

pub mod chat;
pub mod cluster;
mod commands;
pub(crate) mod dock;
pub mod evolution;
#[cfg(any(windows, target_os = "linux"))]
pub(crate) mod environment_setup;
pub mod files;
pub mod media_setup;
mod offline;
mod pinned_tab;
pub mod settings;
pub mod shell;
pub mod widgets;
mod workspace;

pub use shell::Shell;
pub(crate) use status_strip::StatusItem;

#[cfg(all(feature = "desktop", not(target_os = "android")))]
pub(crate) mod browser_document;
