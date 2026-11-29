mod connection;
// neo-local
pub(crate) mod extension_worker;
mod tab_groups;
mod tab_registry;

// neo-local
pub use connection::{BrowserConnectionState, BrowserService, WindowProviderFactory};
pub use tab_groups::{TabGroupColor, color_for_slug, hex_for_slug};
pub use tab_registry::TabRegistry;
