# egui-winit 0.34.1, patched

A verbatim copy of the crates.io `egui-winit` 0.34.1 sources (MIT OR
Apache-2.0; egui's `LICENSE-MIT` and `LICENSE-APACHE` added, since the
published crate carries neither), with one change in `src/lib.rs`, marked
`KLIPP PATCH`: Ctrl+V with no text on the clipboard sends the key.

Upstream turns Ctrl+V (Shift or Alt held or not) into a Paste event
carrying the clipboard's text and sends no key press for it. With no text
on the clipboard (empty, or an image) it sent nothing at all, so Klipp's
own pastes, which take no text from the clipboard (clips, Paste
Attributes, colour nodes), did nothing on their keys until some text had
been copied anywhere. Now the key press goes out in that case, and Klipp's
key matching (`klipp-ui`, `keybindings.rs`) sees it; with text on the
clipboard the Paste event goes out as before. Text fields act on Paste
events only, so they are unchanged.

`paste_event` has tests in `src/lib.rs`. The crate is not a workspace
member, so they run on a copy outside the workspace:
`cp -r vendor/egui-winit /tmp/e && cd /tmp/e && cargo test --lib`.

Wired in through `[patch.crates-io]` in the workspace `Cargo.toml`. Drop
this directory and the patch line when egui-winit sends the key itself, and
move it to the new version (or drop it) when egui is upgraded: the patch
only applies while the locked egui-winit is 0.34.1.
