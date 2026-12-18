//! The interactive viewer is not available on macOS yet: a Mac is a host for now.

use crate::bail;
use crate::util::{Result, Secret};
use crate::viewer::ViewerOptions;

pub fn run(_target: &str, _opts: ViewerOptions, _psk: Secret<32>) -> Result<()> {
    bail!("the viewer is not available on macOS yet (this Mac can be a host)")
}
