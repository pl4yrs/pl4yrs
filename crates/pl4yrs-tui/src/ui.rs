use ratatui::{
    buffer::Buffer,
    layout::{Alignment, Constraint, Flex, Layout, Rect},
    style::{Color, Stylize},
    widgets::{Block, BorderType, Paragraph, Widget},
};

use crate::widgets::PlayerStatusWidget;
use crate::{app::App, widgets::FooterWidget};

const PLAYER_MAX_WIDTH: u16 = 100;
const PLAYER_MAX_HEIGHT: u16 = 10;

impl Widget for &App {
    /// Renders the user interface widgets.
    ///
    // This is where you add new widgets.
    // See the following resources:
    // - https://docs.rs/ratatui/latest/ratatui/widgets/index.html
    // - https://github.com/ratatui/ratatui/tree/master/examples
    fn render(self, area: Rect, buf: &mut Buffer) {
        if self.view == crate::app::AppView::System {
            crate::system_ui::render(self, area, buf);
            return;
        }
        let help_height = if area.height >= 14 { 3 } else { 0 };

        let [help_area, player_area, footer_area] = Layout::vertical([
            Constraint::Length(help_height),
            Constraint::Min(0),
            Constraint::Length(1),
        ])
        .areas(area);

        let block = Block::bordered()
            .title("pl4yrs-tui")
            .title_alignment(Alignment::Center)
            .border_type(BorderType::Rounded);

        let badge = self
            .updates
            .as_ref()
            .map(|updates| {
                if let Some(operation) = &updates.operation
                    && !matches!(
                        operation.stage,
                        pl4yrs_api::updates::UpdateStage::Completed
                            | pl4yrs_api::updates::UpdateStage::Failed
                            | pl4yrs_api::updates::UpdateStage::RolledBack
                    )
                {
                    return format!(" — {:?}", operation.stage);
                }
                updates
                    .candidate
                    .as_ref()
                    .map(|candidate| format!(" — Update available: {}", candidate.version))
                    .unwrap_or_default()
            })
            .unwrap_or_default();
        let text = format!("Tab: System / Updates{badge}\n");

        let paragraph = Paragraph::new(text)
            .block(block)
            .fg(Color::Cyan)
            .bg(Color::Black)
            .centered();

        paragraph.render(help_area, buf);

        let [player_column] =
            Layout::horizontal([Constraint::Length(player_area.width.min(PLAYER_MAX_WIDTH))])
                .flex(Flex::Center)
                .areas(player_area);

        let [player_panel, _remaining] = Layout::vertical([
            Constraint::Length(player_column.height.min(PLAYER_MAX_HEIGHT)),
            Constraint::Min(0),
        ])
        .areas(player_column);

        PlayerStatusWidget::new(self.status.as_ref())
            .pending(self.pending_playback.as_ref())
            .render(player_panel, buf);

        FooterWidget::new(
            self.connection_status.as_ref(),
            self.status.is_some(),
            self.last_error.as_deref(),
        )
        .render(footer_area, buf);
    }
}
