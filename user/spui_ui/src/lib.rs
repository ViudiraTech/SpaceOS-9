/*
 *
 *       user/spui_ui/src/lib.rs
 *       Shared SPUI 4.0 desktop UI toolkit crate for standalone SpaceOS applications
 *
 *       2026/11/14 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

#![allow(dead_code)]

#[path = "../../desktop/src/app.rs"]
pub mod app;
#[path = "../../desktop/src/draw.rs"]
pub mod draw;
#[path = "../../desktop/src/fonts.rs"]
pub mod fonts;
#[path = "../../desktop/src/icons.rs"]
pub mod icons;
#[path = "../../desktop/src/text.rs"]
pub mod text;
#[path = "../../desktop/src/theme.rs"]
pub mod theme;
#[path = "../../desktop/src/ui.rs"]
pub mod ui;
#[path = "../../desktop/src/vortex.rs"]
pub mod vortex;
#[path = "../../desktop/src/x11.rs"]
pub mod x11;
