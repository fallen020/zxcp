// SPDX-License-Identifier: GPL-3.0-or-later

//! One module per command family: manga, search, download, repo, install, and update.

pub(crate) mod download;
pub(crate) mod install;
pub(crate) mod manga;
pub(crate) mod repo;
pub(crate) mod search;
pub(crate) mod update;
