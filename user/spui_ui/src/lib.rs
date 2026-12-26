/*
 *
 *       user/spui_ui/src/lib.rs
 *       Shared SPUI 4.0 desktop UI toolkit crate for standalone SpaceOS applications
 *
 *       2026/11/14 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Everything an SPUI program needs to open a window and draw into it. The
//! desktop shell and each application link this crate; none of them depend on
//! one another.

#![allow(dead_code)]

pub mod app;
pub mod draw;
pub mod fonts;
pub mod gpu;
pub mod icons;
pub mod launch;
pub mod sound;
pub mod text;
pub mod theme;
pub mod ui;
pub mod vortex;
pub mod x11;
