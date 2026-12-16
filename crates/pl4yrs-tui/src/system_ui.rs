use crate::app::App;
use pl4yrs_api::{system::SettingSource, updates::UpdateStage};
use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Rect},
    style::{Color, Style},
    widgets::{Block, Clear, Paragraph, Widget, Wrap},
};

pub fn render(app: &App, area: Rect, buf: &mut Buffer) {
    let mut lines = vec![
        "Tab/Esc: player  g: refresh  u: check  Up/Down: scroll  q: quit".to_owned(),
        "c: channel  a: automatic mode  +/-: idle minutes  s: SSH".to_owned(),
        "i: install and reboot  r: reboot  I/R: explicit playback override".to_owned(),
        String::new(),
        "Administration trusts reachable LAN clients; authentication is not configured.".into(),
        String::new(),
    ];
    if let Some(settings) = &app.settings {
        let pinned = if settings.channel_source == SettingSource::Override {
            " [locked by CLI/environment]"
        } else {
            ""
        };
        lines.push(format!(
            "Release channel: {:?}{pinned} (source: {:?})",
            settings.update.channel, settings.channel_source
        ));
        lines.push(format!(
            "Update policy: {:?}; automatic reboot after {} continuous idle minutes",
            settings.update.mode, settings.update.idle_reboot_minutes
        ));
        if let Some(error) = &settings.config_error {
            lines.push(format!("Configuration warning: {error}"));
        }
    } else {
        lines.push("System settings unavailable or loading; playback remains available.".into());
    }
    if let Some(ssh) = &app.ssh {
        lines.push(format!(
            "SSH: configured {}, actual service {}",
            if ssh.configured { "on" } else { "off" },
            ssh.service_state
        ));
        if let Some(result) = &ssh.last_result {
            lines.push(format!(
                "Last SSH action: {} ({})",
                result.action, result.result
            ));
        }
    }
    if let Some(updates) = &app.updates {
        lines.push(String::new());
        lines.push(format!(
            "Management: updates {}, reboot {}",
            updates.capabilities.updates, updates.capabilities.reboot
        ));
        if let Some(reason) = &updates.capabilities.reason {
            lines.push(format!("Management support: {reason}"));
        }
        lines.push(format!(
            "Image: {}",
            updates.system.as_deref().unwrap_or("unknown")
        ));
        lines.push(format!(
            "Running: {}",
            updates.running_version.as_deref().unwrap_or("unknown")
        ));
        if updates.checking {
            lines.push("Checking releases...".into());
        }
        if let Some(candidate) = &updates.candidate {
            lines.push(format!(
                "Available: {} ({})",
                candidate.version, candidate.asset_name
            ));
        } else if updates.check_error.is_none() && !updates.checking {
            lines.push("No compatible newer release is currently advertised.".into());
        }
        if let Some(error) = &updates.check_error {
            lines.push(format!("Update check: {error}"));
        }
        if let Some(operation) = &updates.operation {
            lines.push(format!(
                "Operation: {:?}{}",
                operation.stage,
                operation
                    .progress
                    .map(|p| format!(" — {p:.1}%"))
                    .unwrap_or_default()
            ));
            if let Some(error) = &operation.error {
                lines.push(format!("Operation error: {error}"));
            }
            if operation.stage == UpdateStage::RebootPending {
                lines.push("Signed update staged; the current system is still running.".into());
            }
            if operation.stage == UpdateStage::RolledBack {
                lines.push("The attempted update did not become the committed system; previous system restored.".into());
            }
            if operation.stage == UpdateStage::RecoveryRequired {
                lines.push(
                    "Automatic retry/reboot is blocked. Inspect the device before recovery.".into(),
                );
            }
        }
        if let Some(seconds) = updates.idle_reboot_remaining_secs {
            lines.push(format!(
                "Automatic reboot in {}m {}s if idle continues",
                seconds / 60,
                seconds % 60
            ));
        }
        if let Some(reason) = &updates.reboot_blocked_reason {
            lines.push(format!("Reboot policy: {reason}"));
        }
    }
    if let Some(error) = &app.system_error {
        lines.push(format!("Request error: {error}"));
    }
    if let Some(error) = &app.system_stream_error {
        let expected = app
            .updates
            .as_ref()
            .and_then(|s| s.operation.as_ref())
            .is_some_and(|op| {
                matches!(
                    op.stage,
                    UpdateStage::Rebooting | UpdateStage::VerifyingBoot
                )
            });
        lines.push(if expected {
            "Reboot requested; waiting to reconnect and verify the new boot...".into()
        } else {
            format!("Update monitoring unavailable: {error}")
        });
    }
    Paragraph::new(lines.join("\n"))
        .scroll((app.system_scroll, 0))
        .block(Block::bordered().title("pl4yrs — System / Updates"))
        .wrap(Wrap { trim: false })
        .render(area, buf);
    if let Some(confirmation) = &app.confirmation {
        let width = area.width.min(76);
        let height = area.height.min(12);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        Clear.render(popup, buf);
        let message = if area.width < 40 || area.height < 10 {
            "Enlarge the terminal to at least 40x10 to review this action. Confirmation is blocked; n/Esc cancels."
        } else {
            confirmation.message.as_str()
        };
        Paragraph::new(message)
            .style(Style::default().fg(Color::Yellow))
            .block(Block::bordered().title("Confirm: y/Enter = yes; n/Esc = cancel"))
            .alignment(Alignment::Left)
            .wrap(Wrap { trim: false })
            .render(popup, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::AppView;

    #[tokio::test]
    async fn system_screen_handles_missing_capabilities_and_small_terminals() {
        let (mut app, _) = App::for_test();
        app.view = AppView::System;
        for area in [
            Rect::new(0, 0, 100, 30),
            Rect::new(0, 0, 20, 5),
            Rect::new(0, 0, 0, 0),
        ] {
            let mut buffer = Buffer::empty(area);
            render(&app, area, &mut buffer);
            if area.width == 100 {
                let text: String = buffer.content.iter().map(|cell| cell.symbol()).collect();
                assert!(text.contains("System settings unavailable"));
                assert!(text.contains("authentication is not configured"));
            }
        }
    }
}
