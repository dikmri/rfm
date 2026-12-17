#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(not(windows))]
compile_error!("rfm requires Windows 10 or later");

#[macro_use]
mod i18n;

mod actions;
mod breadcrumb;
mod chrome;
mod directory_events;
mod fs;
mod icons;
mod preferences;
mod preview;
mod quick_access;
mod settings;
mod shell;
mod terminal;
mod ui;
mod update_install;
mod update_net;
mod update_ui;

// A shell location, never a filesystem destination.
const PC_LOCATION: &str = "shell:MyComputerFolder";
const QUICK_LOCATION: &str = "shell:QuickAccess";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Overview {
    Quick,
    Pc,
}

impl Overview {
    fn at(path: &std::path::Path) -> Option<Self> {
        if path.as_os_str() == PC_LOCATION {
            Some(Self::Pc)
        } else if path.as_os_str() == QUICK_LOCATION {
            Some(Self::Quick)
        } else {
            None
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Quick => tr!("クイック アクセス", "Quick access"),
            Self::Pc => "PC",
        }
    }
}

fn main() {
    if let Some(code) = update_install::run_helper_if_requested() {
        std::process::exit(code);
    }
    ui::run();
}
