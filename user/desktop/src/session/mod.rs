/*
 *
 *       user/desktop/src/session/mod.rs
 *       Full-screen screens outside a user session
 *
 *       2026/10/30 By JiTianYu391
 *       Copyright (C) 2026 ViudiraTech, based on the Apache 2.0 license.
 *
 */

//! Login, first-run setup and power transitions. DDM starts these before or
//! after a user session, so they ship with the desktop.

pub mod greeter;
pub mod oobe;

pub mod oobe_art;
pub mod power_splash;
pub mod session_ui;
