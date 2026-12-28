//! A herd box's title: its open slots, pause and lead's switches.

use std::collections::BTreeMap;

use ratatui::style::Modifier;
use ratatui::text::{Line, Span};

use super::theme::Theme;
use crate::herd::{self, Outline, Paths};
use crate::herd_view::{Herd, View};
use crate::watch;

/// Short names for [`herd::Switches::named`], in its order.
const CHIPS: [&str; 7] = [
    "merge", "install", "rebase", "tasks", "design", "dialogs", "ready",
];

/// Each shown herd's outline, or why its herd file couldn't be read.
#[derive(Debug, Default)]
pub struct Outlines(BTreeMap<String, Result<Outline, String>>);

impl Outlines {
    pub fn read(paths: &Paths, view: &View) -> Outlines {
        Outlines(
            view.herds
                .iter()
                .map(|h| {
                    let outline = herd::outline(paths, &h.name).map_err(|e| format!("{e:#}"));
                    (h.name.clone(), outline)
                })
                .collect(),
        )
    }

    /// One line per herd file that couldn't be read, then `config.toml`'s
    /// problem once however many herds hit it.
    pub fn problems(&self) -> Vec<String> {
        let mut config = std::collections::BTreeSet::new();
        let mut lines = vec![];
        for (herd, outline) in &self.0 {
            match outline {
                Err(e) => lines.push(format!("{herd}: {e}")),
                Ok(outline) => config.extend(outline.defaults_problem.clone()),
            }
        }
        lines.extend(config.into_iter().map(|e| format!("lead switches: {e}")));
        lines
    }

    /// `gated`: every member waits while the lead's gates are open.
    pub fn title(&self, herd: &Herd, gated: bool, theme: Theme) -> Line<'static> {
        let outline = self.0.get(&herd.name);
        let followed = (herd.sharing.as_ref()).filter(|tag| tag.is_followed());
        let slots = match outline {
            _ if let Some(tag) = followed => {
                let stale = herd.stale_since.as_deref().map(crate::away::stale_text);
                let stale = stale.map(|stale| format!(" · {stale}"));
                format!(" · {}{}", tag.text(), stale.unwrap_or_default())
            }
            Some(Ok(Outline { max: Some(max), .. })) => {
                format!(" · {}/{max} slots", herd.slots)
            }
            Some(Ok(_)) => String::new(),
            None | Some(Err(_)) => " · ? slots".into(),
        };
        let mut spans = vec![Span::styled(
            format!(" {}{slots}", herd.name),
            Modifier::BOLD,
        )];
        if herd.members.is_empty() && herd.paused.is_none() {
            spans.push(Span::styled(" (retired only)", Modifier::BOLD));
        }
        // Before the chips, so a narrow box cuts the chips and not the pause.
        if let Some(pause) = &herd.paused {
            // The glyph says paused, leaving the width to the reason.
            let shown = pause.shown_reason().unwrap_or_else(|| "paused".into());
            spans.push(Span::raw("  "));
            spans.push(Span::styled(format!("⏸ {shown}"), theme.paused()));
        }
        if gated {
            spans.push(Span::raw("  "));
            spans.push(Span::styled("waiting on gates", theme.label()));
        }
        if let Some(wait) = herd.lead_wait.filter(|w| w.waiting > 0) {
            spans.push(Span::raw("  "));
            spans.push(Span::styled(wait.text(), theme.label()));
            if wait.saturated {
                spans.push(Span::styled(
                    format!("  {}", watch::line::SATURATED),
                    theme.label(),
                ));
            }
        }
        if let Some(Ok(Outline {
            switches: Some(switches),
            ..
        })) = outline
        {
            for (i, (chip, (_, on))) in CHIPS.into_iter().zip(switches.named()).enumerate() {
                spans.push(Span::raw(if i == 0 { "  " } else { " " }));
                spans.push(Span::styled(chip, theme.toggle(on)));
            }
        }
        spans.push(Span::raw(" "));
        Line::from(spans)
    }
}
