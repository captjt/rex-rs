//! Window layouts: the trees of blocks and splits that `session.create`, `session.new_window`,
//! `session.new_split` and `session.new_layer` take.
//!
//! The server's schema leaves layouts untyped, so this module owns their shape.
//!
//! ```
//! use rex::layout::Layout;
//! use rex::api::terminal::ShellOptions;
//!
//! let layout = Layout::hsplit(
//!     Layout::shell().label("editor"),
//!     Layout::terminal(ShellOptions::command(["tail", "-f", "log.txt"])).label("logs"),
//! )
//! .ratio(0.6);
//! assert_eq!(serde_json::to_value(&layout).unwrap()["split"]["direction"], "horizontal");
//! ```

use crate::api::terminal::{SHELL_FLAVOR, ShellOptions};
use crate::api::types::Direction;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Options for one block flavor, such as [`ShellOptions`] for `com.superlogical.terminal.shell`.
pub trait FlavorOptions: Serialize {
    /// The flavor these options are for.
    const FLAVOR: &'static str;
}

/// A layout node: one new block, or a split between two nodes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    /// Starts one new block.
    Block(BlockNode),
    /// Divides its space between two nodes.
    Split(SplitNode),
}

/// A node that starts one block from a flavor.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlockNode {
    /// The flavor to start, such as `com.superlogical.terminal.shell`.
    pub flavor: String,
    /// The block's label, shown on its pane.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Options in the shape of the flavor's options schema.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub options: Value,
}

/// A node that divides its space between `before` and `after`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SplitNode {
    /// `horizontal` puts `before` left of `after`; `vertical` puts it on top.
    pub direction: Direction,
    /// The node on the left or top.
    pub before: Box<Layout>,
    /// The node on the right or bottom.
    pub after: Box<Layout>,
    /// The fraction of the space `before` gets, between 0 and 1 exclusive. Defaults to 0.5.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f64>,
}

impl Layout {
    /// A terminal running the user's shell.
    pub fn shell() -> Self {
        Self::flavor(SHELL_FLAVOR)
    }

    /// A terminal with options, such as a command to run instead of a shell.
    pub fn terminal(options: ShellOptions) -> Self {
        Self::block(options)
    }

    /// A block of any flavor, with that flavor's typed options.
    pub fn block<O: FlavorOptions>(options: O) -> Self {
        // Options structs are plain data, so serializing them can't fail.
        let options = serde_json::to_value(&options).unwrap_or(Value::Null);
        Self::Block(BlockNode { flavor: O::FLAVOR.to_owned(), label: None, options })
    }

    /// A block of a flavor by name, with no options.
    pub fn flavor(flavor: impl Into<String>) -> Self {
        Self::Block(BlockNode { flavor: flavor.into(), label: None, options: Value::Null })
    }

    /// Splits the space with `before` on the left and `after` on the right.
    pub fn hsplit(before: Layout, after: Layout) -> Self {
        Self::split(Direction::Horizontal, before, after)
    }

    /// Splits the space with `before` on top and `after` below.
    pub fn vsplit(before: Layout, after: Layout) -> Self {
        Self::split(Direction::Vertical, before, after)
    }

    /// Splits the space in a direction.
    pub fn split(direction: Direction, before: Layout, after: Layout) -> Self {
        Self::Split(SplitNode { direction, before: Box::new(before), after: Box::new(after), ratio: None })
    }

    /// Sets a block node's label. Has no effect on a split.
    pub fn label(mut self, label: impl Into<String>) -> Self {
        if let Self::Block(b) = &mut self {
            b.label = Some(label.into());
        }
        self
    }

    /// Sets a block node's options as JSON, for flavors created by name with [`Layout::flavor`]
    /// such as block plugins. Has no effect on a split.
    pub fn options(mut self, options: Value) -> Self {
        if let Self::Block(b) = &mut self {
            b.options = options;
        }
        self
    }

    /// Sets a split's ratio, the fraction of the space `before` gets. Has no effect on a block.
    pub fn ratio(mut self, ratio: f64) -> Self {
        if let Self::Split(s) = &mut self {
            s.ratio = Some(ratio);
        }
        self
    }

    /// The number of blocks the layout starts, which is how many IDs the server returns.
    pub fn block_count(&self) -> usize {
        match self {
            Self::Block(_) => 1,
            Self::Split(s) => s.before.block_count() + s.after.block_count(),
        }
    }
}

impl ShellOptions {
    /// Options that run a program and its arguments instead of an interactive shell.
    ///
    /// The user's shell still reads its startup files first, so the program is found on the
    /// `PATH` they set. Set [`ShellOptions::shell`] to `"none"` to run it directly.
    pub fn command<I, S>(argv: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self { command: argv.into_iter().map(Into::into).collect(), ..Default::default() }
    }

    /// Sets the working directory.
    pub fn cwd(mut self, dir: impl Into<String>) -> Self {
        self.cwd = Some(dir.into());
        self
    }

    /// Sets an environment variable for the program.
    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.insert(key.into(), Some(value.into()));
        self
    }

    /// Removes an environment variable the program would otherwise inherit.
    pub fn unset_env(mut self, key: impl Into<String>) -> Self {
        self.env.insert(key.into(), None);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn layout_wire_shape() {
        let l = Layout::vsplit(Layout::shell().label("a"), Layout::terminal(ShellOptions::command(["ls"]).cwd("/tmp")))
            .ratio(0.25);
        assert_eq!(
            serde_json::to_value(&l).unwrap(),
            json!({"split": {
                "direction": "vertical",
                "before": {"block": {"flavor": "com.superlogical.terminal.shell", "label": "a"}},
                "after": {"block": {"flavor": "com.superlogical.terminal.shell", "options": {"command": ["ls"], "cwd": "/tmp"}}},
                "ratio": 0.25
            }})
        );
        assert_eq!(l.block_count(), 2);
    }

    #[test]
    fn env_none_unsets() {
        let o = ShellOptions::default().env("A", "1").unset_env("B");
        assert_eq!(serde_json::to_value(&o).unwrap(), json!({"env": {"A": "1", "B": null}}));
    }

    #[test]
    fn flavor_with_dynamic_options() {
        let l = Layout::flavor("com.example.notes.pad").options(json!({"file": "todo.md"})).label("notes");
        assert_eq!(
            serde_json::to_value(&l).unwrap(),
            json!({"block": {"flavor": "com.example.notes.pad", "label": "notes", "options": {"file": "todo.md"}}})
        );
    }
}
