use std::path::PathBuf;
use std::time::Duration;

use anybytes::Bytes;
use anyhow::{bail, Result};

use crate::out::Out;

/// A maintained notebook composition, not a binary or a filesystem path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Dashboard,
    Schemas,
    Colony,
    Rules,
    Quota,
    Discord,
    Files,
    Code,
    KnowledgeHealth,
    Profiles,
    Memory,
    Messages,
    Events,
    Teams,
    Diagnostics,
}

impl Target {
    pub const ALL: [Self; 15] = [
        Self::Dashboard,
        Self::Schemas,
        Self::Colony,
        Self::Rules,
        Self::Quota,
        Self::Discord,
        Self::Files,
        Self::Code,
        Self::KnowledgeHealth,
        Self::Profiles,
        Self::Memory,
        Self::Messages,
        Self::Events,
        Self::Teams,
        Self::Diagnostics,
    ];

    pub fn name(self) -> &'static str {
        match self {
            Self::Dashboard => "dashboard",
            Self::Schemas => "schemas",
            Self::Colony => "colony",
            Self::Rules => "rules",
            Self::Quota => "quota",
            Self::Discord => "discord",
            Self::Files => "files",
            Self::Code => "code",
            Self::KnowledgeHealth => "knowledge-health",
            Self::Profiles => "profiles",
            Self::Memory => "memory",
            Self::Messages => "messages",
            Self::Events => "events",
            Self::Teams => "teams",
            Self::Diagnostics => "diagnostics",
        }
    }

    /// Original notebook card order, including the shared storage top bar.
    pub fn card_names(self) -> &'static [&'static str] {
        match self {
            Self::Dashboard => &[
                "storage",
                "profiles",
                "colony",
                "rules",
                "quota",
                "timeline",
                "knowledge-health",
                "knowledge",
                "goals",
                "priority-game",
                "decisions",
                "mail",
                "events",
                "messages",
                "discord",
                "teams",
                "relations",
                "memory",
                "files",
                "code",
                "diagnostics",
                "schemas",
            ],
            Self::Schemas => &["storage", "schemas"],
            Self::Colony => &["storage", "colony"],
            Self::Rules => &["storage", "rules"],
            Self::Quota => &["storage", "quota"],
            Self::Discord => &["storage", "discord"],
            Self::Files => &["storage", "files"],
            Self::Code => &["storage", "code"],
            Self::KnowledgeHealth => &["storage", "knowledge-health"],
            Self::Profiles => &["storage", "profiles"],
            Self::Memory => &["storage", "memory"],
            Self::Messages => &["storage", "messages"],
            Self::Events => &["storage", "events"],
            Self::Teams => &["storage", "teams"],
            Self::Diagnostics => &["storage", "diagnostics"],
        }
    }
}

/// Explicit renderer and resident-output bounds. The byte bound counts encoded
/// PNGs, not transport base64 or raw GPU allocations. A large card may already
/// have been rendered when its next PNG exceeds an output bound.
#[derive(Clone, Copy, Debug)]
pub struct CaptureOptions {
    pub scale: f32,
    pub settle_timeout: Duration,
    pub max_images: usize,
    pub max_bytes: usize,
}
impl Default for CaptureOptions {
    fn default() -> Self {
        Self {
            scale: 2.0,
            settle_timeout: Duration::from_millis(2000),
            max_images: 64,
            max_bytes: 4 * 1024 * 1024,
        }
    }
}
impl CaptureOptions {
    /// Validate every caller-controlled bound before GPU or pile acquisition.
    pub fn validate(&self) -> Result<()> {
        if !self.scale.is_finite() || !(0.25..=4.0).contains(&self.scale) {
            bail!("capture scale must be finite and in 0.25..=4");
        }
        if self.settle_timeout > Duration::from_secs(5) {
            bail!("capture settle timeout must be at most 5000 ms per layout pass");
        }
        if !(1..=256).contains(&self.max_images) {
            bail!("capture max_images must be in 1..=256");
        }
        if !(1..=32 * 1024 * 1024).contains(&self.max_bytes) {
            bail!("capture max_bytes must be in 1..=33554432");
        }
        Ok(())
    }
}

/// One encoded image in notebook order. All indices are zero-based; a tall
/// card has several successive pages. `png` contains bytes, never a host path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CapturePage {
    pub card_index: usize,
    pub page_index: usize,
    pub page_count: usize,
    pub width: u32,
    pub height: u32,
    pub png: Bytes,
}
impl CapturePage {
    pub fn emit(&self, target: Target, out: &mut Out<'_>) -> Result<()> {
        out.line(
            serde_json::json!({
                "target": target.name(),
                "card_index": self.card_index,
                "card": target.card_names().get(self.card_index),
                "page_index": self.page_index,
                "page_count": self.page_count,
                "width": self.width,
                "height": self.height,
                "mime_type": "image/png",
            })
            .to_string(),
        )?;
        out.image(self.png.clone(), "image/png")
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CaptureSummary {
    pub images: usize,
    pub bytes: usize,
}

/// Launcher-owned storage configuration. Constructing a Viewer does no I/O.
#[derive(Clone, Debug)]
pub struct Viewer {
    pub(crate) storage: crate::storage::Storage,
    /// Authorship claim for writes the standalone host performs (a Relations
    /// label or id), never inferred inside a widget.
    pub(crate) persona: Option<String>,
}
impl Viewer {
    pub fn new(pile: impl Into<PathBuf>, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile.into(), key))
    }

    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self {
            storage,
            persona: None,
        }
    }

    /// Attribute host-performed writes, such as priority-game answers.
    pub fn with_persona(mut self, persona: Option<String>) -> Self {
        self.persona = persona;
        self
    }

    pub fn capture(
        &self,
        target: Target,
        options: &CaptureOptions,
        out: &mut Out<'_>,
    ) -> Result<CaptureSummary> {
        self.capture_with(target, options, |page| page.emit(target, out))
    }

    /// Render with synchronous typed delivery. The first renderer or consumer
    /// error is returned; accepted pages are not retried or rerouted.
    pub fn capture_with(
        &self,
        target: Target,
        options: &CaptureOptions,
        mut emit: impl FnMut(CapturePage) -> Result<()>,
    ) -> Result<CaptureSummary> {
        options.validate()?;
        #[cfg(all(feature = "widgets", not(target_arch = "wasm32")))]
        {
            let viewer = self.clone();
            let mut budget = OutputBudget::new(*options);
            GORBIE::NotebookConfig::new(format!("faculties {} capture", target.name()))
                .capture(
                    GORBIE::CaptureOptions {
                        pixels_per_point: options.scale,
                        settle_timeout: options.settle_timeout,
                    },
                    move |nb| super::compose(nb, &viewer, target),
                    |image| {
                        budget
                            .accept(
                                CapturePage {
                                    card_index: image.card_index,
                                    page_index: image.tile_index,
                                    page_count: image.tile_count,
                                    width: image.width,
                                    height: image.height,
                                    png: image.bytes.into(),
                                },
                                &mut emit,
                            )
                            .map_err(anyhow::Error::into_boxed_dyn_error)
                    },
                )
                .map_err(anyhow::Error::from_boxed)?;
            Ok(budget.summary)
        }
        #[cfg(not(all(feature = "widgets", not(target_arch = "wasm32"))))]
        {
            let _ = (target, &mut emit, &self.storage);
            bail!("resident notebook capture requires the native `widgets` feature; no GPU or pile was opened")
        }
    }
}

#[cfg(any(test, all(feature = "widgets", not(target_arch = "wasm32"))))]
struct OutputBudget {
    options: CaptureOptions,
    summary: CaptureSummary,
}
#[cfg(any(test, all(feature = "widgets", not(target_arch = "wasm32"))))]
impl OutputBudget {
    fn new(options: CaptureOptions) -> Self {
        Self {
            options,
            summary: CaptureSummary::default(),
        }
    }
    fn accept(
        &mut self,
        page: CapturePage,
        emit: &mut impl FnMut(CapturePage) -> Result<()>,
    ) -> Result<()> {
        let bytes = self
            .summary
            .bytes
            .checked_add(page.png.len())
            .ok_or_else(|| anyhow::anyhow!("capture byte count overflow"))?;
        if self.summary.images >= self.options.max_images || bytes > self.options.max_bytes {
            bail!("capture output exceeds max_images/max_bytes; accepted pages are retained, not retried");
        }
        emit(page)?;
        self.summary.images += 1;
        self.summary.bytes = bytes;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page() -> CapturePage {
        CapturePage {
            card_index: 0,
            page_index: 0,
            page_count: 1,
            width: 1,
            height: 1,
            png: Bytes::from(vec![1_u8, 2, 3]),
        }
    }

    #[test]
    fn budgets_reject_next_output_without_repeating_accepted_pages() {
        for options in [
            CaptureOptions {
                max_images: 1,
                ..Default::default()
            },
            CaptureOptions {
                max_bytes: 5,
                ..Default::default()
            },
        ] {
            let mut budget = OutputBudget::new(options);
            let mut seen = 0;
            budget
                .accept(page(), &mut |_| {
                    seen += 1;
                    Ok(())
                })
                .unwrap();
            assert!(budget
                .accept(page(), &mut |_| {
                    seen += 1;
                    Ok(())
                })
                .is_err());
            assert_eq!(seen, 1);
            assert_eq!(
                budget.summary,
                CaptureSummary {
                    images: 1,
                    bytes: 3
                }
            );
        }
    }

    #[test]
    fn failed_emission_does_not_claim_acceptance() {
        let mut budget = OutputBudget::new(CaptureOptions::default());
        assert!(budget
            .accept(page(), &mut |_| bail!("closed receiver"))
            .is_err());
        assert_eq!(budget.summary, CaptureSummary::default());
    }
}
