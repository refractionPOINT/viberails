mod event;
mod hook;
pub use hook::{codex_hook, hook};

mod install;
pub use install::binary_location;
pub use install::install;
pub use install::install_binary;
pub use install::uninstall_all;
pub use install::uninstall_hooks;
pub(crate) use install::{is_current_executable, safe_remove_file};

mod refresh;
pub use refresh::refresh_hooks;

mod list;
pub use list::list;
