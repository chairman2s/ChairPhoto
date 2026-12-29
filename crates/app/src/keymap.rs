//! Actions, key contexts and the keymap.
//!
//! **Contexts.** Every view that owns keys sets one of the [`contexts`] with `.key_context(..)`
//! and tracks focus; GPUI matches bindings against the focused element's context stack and
//! the deepest context wins (shell-apis.md § 3). So an overlay (Duel, Proof sheet, a menu)
//! outranks the view under it only while it is focused: it focuses itself on open and gives
//! focus back on close. App-wide keys bind in [`contexts::ROOT`], never with no context — a
//! context-less binding ties with the deepest context and wins on load order.
//!
//! **Adding a key.** Declare the action in the `actions!` list of the module that handles it,
//! add one row to [`bindings`] with its context, and handle it with `.on_action` on the view
//! that sets that context (or `cx.on_action` for app-global ones such as [`Quit`]).

use crate::shell::actions::{FindByPointing, FindPhotos, PanelKeyLeft, PanelKeyRight};
use gpui_kit::{actions, KeyBinding, NoAction};

/// Key-context names, one per surface that owns keys. Ported surfaces use these names so
/// bindings and views agree; the React key handlers they replace are listed per row in
/// `docs/plans/gpui/parity.md`.
pub mod contexts {
    /// The shell's root view: app-wide keys (quit, reload theme, panel toggles).
    pub const ROOT: &str = "ChairPhoto";
    /// The library grid (culling keys, selection).
    pub const LIBRARY: &str = "Library";
    /// The "Stack bursts" dialog over the Library.
    pub const STACK_DIALOG: &str = "StackProposals";
    /// The inline loupe over the grid, and the pop-out loupe window.
    pub const LOUPE: &str = "Loupe";
    /// The pop-out loupe window, while a Darkroom proof sheet is up there (#250 second
    /// review): replaces [`LOUPE`] on the same root div for as long as a sheet is dealt, so
    /// ←/→/↑/↓/Enter/Esc reach it (real row moves for ↑/↓, not `LOUPE`'s own ⇄ step/extend
    /// conflation) and `LOUPE`'s own keys — Shift+arrows, Ctrl+A, C included — are
    /// unreachable meanwhile, the same way the Darkroom's own `PROOF_SHEET` already outranks
    /// `DARKROOM` while the sheet has focus there.
    pub const POPOUT_PROOF_SHEET: &str = "PopoutProofSheet";
    /// A module's card in the pop-out loupe, while it shows a photo full-size (#110).
    pub const LOUPE_CARD: &str = "LoupeCard";
    /// Compare (duel/grid modes).
    pub const COMPARE: &str = "Compare";
    /// The full-screen, keyboard-only cull session.
    pub const CULL: &str = "Cull";
    /// The Darkroom (develop) stage.
    pub const DARKROOM: &str = "Darkroom";
    /// The Darkroom's Duel overlay.
    pub const DUEL: &str = "Duel";
    /// The Darkroom's Proof sheet overlay.
    pub const PROOF_SHEET: &str = "ProofSheet";
    /// An open dropdown menu: gpui-component's `PopupMenu` context (its own bindings: Escape,
    /// ↑/↓/←/→, Enter). The keymap mutes the shell's keys in it, as React's open menu
    /// swallowed every key but its own.
    pub const MENU: &str = "PopupMenu";
    /// The Tag graph's main view (`modules::tag_graph`).
    pub const TAG_GRAPH: &str = "TagGraph";
    /// "Find by pointing" (`modules::find`).
    pub const FIND: &str = "FindByPointing";
    /// A focused text input (gpui-base's `Input` context): typed characters are text, not
    /// shortcuts (React's `INPUT`/`TEXTAREA` guard).
    pub const INPUT: &str = "Input";
}

/// Single-key shell shortcuts that must not fire while a menu or a text input has focus.
/// The Library's culling keys need no entry: they bind in [`contexts::LIBRARY`], which no
/// menu or input sits inside.
const MUTED_IN_MENUS_AND_INPUTS: &[&str] = &["[", "]", "/"];

/// One-key shortcuts of views that hold a text input (the loupe holds the faces overlay's
/// person picker): inside an input they are typed. Without this, "p" in the picker ran Pick
/// and stepped to the next photo (2026-12-23). `every_plain_key_is_typed_in_an_input` checks
/// that every unmodified printable binding is listed here or in [`MUTED_IN_MENUS_AND_INPUTS`].
const TYPED_IN_INPUTS: &[&str] =
    &["0", "1", "2", "3", "4", "5", "p", "x", "u", "r", "y", "g", "b", "v", "n", "c", "k", "h", "l", "?", "space", "f"];

actions!(
    chairphoto,
    [
        /// Quit the app (clean exit: crash markers cleared).
        Quit,
        /// Re-read the system theme now and apply it.
        ReloadTheme,
    ]
);

/// The keymap. One row per binding: keystroke, action, context.
///
/// The shell's own keys are App.tsx's panel toggles (`[`, `]`, as key-only actions the root
/// gates by the surface shown: Library — grid, loupe, Compare — yes; Darkroom, module views
/// and cull sessions no, whatever has focus) and
/// Menu.tsx's menu keys, which gpui-component's `PopupMenu` binds itself. The rest of
/// App.tsx's window handler — culling, Compare, loupe — binds with its views
/// ([`crate::library::bindings`], [`crate::loupe::bindings`]).
pub fn bindings() -> Vec<KeyBinding> {
    let mut bindings = vec![
        KeyBinding::new("ctrl-q", Quit, Some(contexts::ROOT)),
        KeyBinding::new("ctrl-shift-r", ReloadTheme, Some(contexts::ROOT)),
        KeyBinding::new("ctrl-f", FindPhotos, Some(contexts::ROOT)),
        KeyBinding::new("[", PanelKeyLeft, Some(contexts::ROOT)),
        KeyBinding::new("]", PanelKeyRight, Some(contexts::ROOT)),
        KeyBinding::new("/", FindByPointing, Some(contexts::ROOT)),
    ];
    // The Tag graph's window keydown handler (Escape) moves to its focused view.
    #[cfg(feature = "tag-graph")]
    bindings.push(KeyBinding::new("escape", crate::modules::tag_graph::Back, Some(contexts::TAG_GRAPH)));
    #[cfg(feature = "find")]
    bindings.extend(crate::modules::find::bindings());
    // A deeper `NoAction` outranks the root binding for the same keystroke.
    for key in MUTED_IN_MENUS_AND_INPUTS {
        bindings.push(KeyBinding::new(key, NoAction, Some(contexts::MENU)));
        bindings.push(KeyBinding::new(key, NoAction, Some(contexts::INPUT)));
    }
    for key in TYPED_IN_INPUTS {
        bindings.push(KeyBinding::new(key, NoAction, Some(contexts::INPUT)));
    }
    bindings.extend(crate::library::bindings());
    bindings.extend(crate::loupe::bindings());
    bindings
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every binding of an unmodified printable key (or space), in any context, is muted in a
    /// text input, so a view that holds an input never runs it while the user types — the
    /// loupe's "p" did (2026-12-23). A new one-key shortcut must join [`TYPED_IN_INPUTS`].
    #[test]
    fn every_plain_key_is_typed_in_an_input() {
        let muted: Vec<&str> = TYPED_IN_INPUTS.iter().chain(MUTED_IN_MENUS_AND_INPUTS).copied().collect();
        for binding in bindings() {
            let [stroke] = binding.keystrokes() else { continue };
            let stroke = stroke.inner();
            let plain = !stroke.modifiers.modified();
            let printable = stroke.key == "space" || stroke.key.chars().count() == 1;
            if plain && printable {
                assert!(muted.contains(&stroke.key.as_str()), "{:?} is bound but types nothing in an input", stroke.key);
            }
        }
    }

    /// No key does two things: bound once per context, and a key of the whole window is not
    /// taken over by a view inside it, but where it is muted on purpose.
    #[test]
    fn no_key_is_bound_twice() {
        use std::collections::HashMap;
        let mut bound: HashMap<(String, String), String> = HashMap::new();
        for binding in bindings() {
            if binding.action().partial_eq(&NoAction) {
                continue;
            }
            let keys: Vec<String> = binding.keystrokes().iter().map(|k| k.inner().unparse()).collect();
            let context = binding.predicate().map_or("".into(), |p| p.to_string());
            let action = binding.action().name().to_string();
            if let Some(other) = bound.insert((keys.join(" "), context.clone()), action.clone()) {
                panic!("{keys:?} in {context} is both {other} and {action}");
            }
        }
        for ((keys, context), action) in &bound {
            let whole = bound.get(&(keys.clone(), contexts::ROOT.to_string())).filter(|_| context != contexts::ROOT);
            assert!(whole.is_none(), "{keys}: {whole:?} everywhere, but {action} in {context}");
        }
    }
}
