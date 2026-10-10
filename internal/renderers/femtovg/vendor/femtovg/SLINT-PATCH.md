# External render-target origin delta

Source: crates.io femtovg 0.20.4, dual MIT/Apache-2.0.
Crate archive SHA256: `35695993a8264f5dfa8facc135c003965cea40d83705b49e0f8c3a3b632a2171`.

Only `src/renderer/opengl.rs` is changed from that source: an opt-in validated
clip-control callback selects upper-left viewport origin for the external
Screen framebuffer, lower-left for internal image targets, with matching clear
rectangle coordinates. Default rendering is unchanged. This preserves glyph
winding/stencil behavior without a full-frame copy or GL interception.

Slint's OpenGLInterface declares external target identity/origin and validates
GL_EXT_clip_control before enabling it. The host retains FBO ownership.
Upstreaming/rebase removal follows the Slint fork's owning patch contract.
