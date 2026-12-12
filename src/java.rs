//! `syncraft list-java` — show every Java runtime detected on this machine.

use console_info::Ui;
use tabled::{builder::Builder, settings::Style};

use crate::error::Error;
use crate::message::{MessageKey, translate};

pub fn run() -> Result<(), Error> {
    let mut installations = java_detect::detect();
    installations.sort_by(|left, right| {
        left.version
            .cmp(&right.version)
            .then_with(|| left.path.cmp(&right.path))
    });

    if installations.is_empty() {
        Ui::get().echo(&translate(&MessageKey::JavaListEmpty));
        return Ok(());
    }

    let mut table = Builder::new();
    table.push_record([
        translate(&MessageKey::JavaColumnVersion),
        translate(&MessageKey::JavaColumnPath),
    ]);
    for java in installations {
        table.push_record([java.version.to_string(), java.path.display().to_string()]);
    }

    let mut table = table.build();
    table.with(Style::modern());
    Ui::get().echo(&table.to_string());
    Ok(())
}
