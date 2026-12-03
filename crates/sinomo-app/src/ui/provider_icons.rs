//! Provider artwork from https://github.com/lobehub/lobe-icons,
//! @lobehub/icons-static-svg 1.107.0. The original SVGs and MIT license
//! are bundled in assets/provider-icons.
use super::kit::ThemeReader;
use crate::state::Shared;
use sui::{
    ActionCard, Alignment, ArrangeCtx, Constraints, DefaultTheme, Flex, FlexItem, ImageHandle,
    ImageSource, MeasureCtx, PaintCtx, Rect, RegisteredImage, SemanticsCtx, Signal, Size, Widget,
    WidgetPod, WidgetPodMutVisitor, WidgetPodVisitor,
};

macro_rules! svg {
    ($file:literal) => {
        include_str!(concat!("../../assets/provider-icons/", $file, ".svg"))
    };
}

const ART: &[(&str, &str)] = &[
    ("anthropic", svg!("anthropic")),
    ("openai", svg!("openai")),
    ("gemini", svg!("gemini-color")),
    ("agy", svg!("antigravity-color")),
    ("deepseek", svg!("deepseek-color")),
    ("nvidia", svg!("nvidia-color")),
    ("grok", svg!("grok")),
    ("kimi", svg!("kimi-color")),
    ("openrouter", svg!("openrouter")),
    ("qwen", svg!("qwen-color")),
    ("zai", svg!("zai")),
    ("codex", svg!("codex-color")),
    ("github-copilot", svg!("githubcopilot")),
    ("claude", svg!("claude-color")),
    ("ollama", svg!("ollama")),
    ("lmstudio", svg!("lmstudio")),
    ("claude-code-agent", svg!("claudecode-color")),
];

pub(super) struct ProviderIcon {
    slot: usize,
    uses_text_color: bool,
    theme: Signal<DefaultTheme>,
    size: f32,
}

impl ProviderIcon {
    fn slot(provider: &str) -> Option<usize> {
        let brand = match sinomo_runtime::api::lm::model_transport_id(provider) {
            "codex-agent" => "codex",
            other => other,
        };
        ART.iter().position(|&(id, _)| id == brand)
    }

    pub(super) fn new(shared: &Shared, provider: &str, size: f32) -> Option<Self> {
        let slot = Self::slot(provider)?;
        Some(Self {
            slot,
            uses_text_color: ART[slot].1.contains("currentColor"),
            theme: shared.signals().theme.clone(),
            size,
        })
    }

    fn draw(&self, ctx: &mut PaintCtx, rect: Rect) {
        let dark = self.uses_text_color && ctx.observe(&self.theme).surfaces.dark;
        // Separate from SUI's widget-owned handles and the app's other image resources.
        let handle =
            ImageHandle::new(0x4c4f_4245_0000_0000 + 2 * self.slot as u64 + u64::from(dark));
        if !ctx.image_registered(handle) {
            let Ok(image) = rasterize(ART[self.slot].1, dark) else {
                return;
            };
            ctx.register_image(handle, image);
        }
        ctx.draw_image_source(rect, ImageSource::new(handle));
    }
}

fn rasterize(svg: &str, dark: bool) -> sui::Result<RegisteredImage> {
    // Standalone SVGs have no enclosing text color to inherit. Keep fixed
    // brand accents (including the blue stroke in Kimi) in both themes.
    let ink = if dark { "#edf0f3" } else { "#202328" };
    RegisteredImage::from_svg_at_size(64, 64, svg.replace("currentColor", ink))
}

impl Widget for ProviderIcon {
    fn measure(&mut self, _ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        constraints.clamp(Size::new(self.size, self.size))
    }

    fn paint(&self, ctx: &mut PaintCtx) {
        self.draw(ctx, ctx.bounds());
    }
}

pub(super) fn with_label(shared: &Shared, provider: &str, label: impl Widget + 'static) -> Flex {
    let mut row = Flex::horizontal().align_items(Alignment::Center).gap(6.);
    if let Some(icon) = ProviderIcon::new(shared, provider, 18.) {
        row = row.with_item(icon, FlexItem::new().no_shrink());
    }
    row.with_child(label)
}

/// The native action card owns focus, activation, and the entire hit target.
pub(super) struct ProviderTile {
    button: WidgetPod,
    icon: Option<ProviderIcon>,
    stacked: bool,
}

impl ProviderTile {
    pub(super) const PREFERRED_WIDTH: f32 = 146.;
    const INSET: f32 = 10.;

    pub(super) fn new(
        shared: &Shared,
        reader: &ThemeReader,
        provider: &str,
        button: ActionCard,
        stacked: bool,
    ) -> Self {
        let icon = ProviderIcon::new(shared, provider, 23.);
        let icon_space = icon.as_ref().map_or(0., |icon| icon.size + 7.);
        let theme = reader.clone();
        let button = button
            .theme_when(move || {
                let mut theme = theme();
                theme.metrics.action_card_chevron_size = 0.;
                theme.metrics.action_card_trailing_gap = 0.;
                theme.metrics.action_card_accent_width = 0.;
                theme
            })
            .tone(sui::SemanticTone::Neutral)
            .min_width(0.)
            .min_height(54.)
            .padding(sui::Insets {
                left: if stacked {
                    Self::INSET
                } else {
                    Self::INSET + icon_space
                },
                right: Self::INSET,
                top: if stacked { 6. + icon_space } else { 6. },
                bottom: 6.,
            });
        Self {
            button: WidgetPod::new(button),
            icon,
            stacked,
        }
    }
}

impl Widget for ProviderTile {
    fn measure(&mut self, ctx: &mut MeasureCtx, constraints: Constraints) -> Size {
        // Equal natural widths keep fractional grid tracks aligned across both groups.
        let measured = self.button.measure(ctx, constraints);
        constraints.clamp(Size::new(Self::PREFERRED_WIDTH, measured.height))
    }
    fn intrinsic_size(
        &mut self,
        ctx: &mut MeasureCtx,
        axis: sui::Axis,
        cross: f32,
    ) -> sui::IntrinsicSize {
        match axis {
            sui::Axis::Horizontal => sui::IntrinsicSize::new(0., Self::PREFERRED_WIDTH),
            sui::Axis::Vertical => self.button.intrinsic_size(ctx, axis, cross),
        }
    }
    fn arrange(&mut self, ctx: &mut ArrangeCtx, bounds: Rect) {
        self.button.arrange(ctx, bounds);
    }
    fn paint(&self, ctx: &mut PaintCtx) {
        self.button.paint(ctx);
        if let Some(icon) = &self.icon {
            let bounds = ctx.bounds();
            icon.draw(
                ctx,
                Rect::new(
                    bounds.x() + Self::INSET,
                    bounds.y()
                        + if self.stacked {
                            8.
                        } else {
                            (bounds.height() - icon.size) * 0.5
                        },
                    icon.size,
                    icon.size,
                ),
            );
        }
    }
    fn semantics(&self, ctx: &mut SemanticsCtx) {
        self.button.semantics(ctx);
    }
    fn visit_children(&self, visitor: &mut dyn WidgetPodVisitor) {
        visitor.visit(&self.button);
    }
    fn visit_children_mut(&mut self, visitor: &mut dyn WidgetPodMutVisitor) {
        visitor.visit(&mut self.button);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::config::CONFIGURABLE_PROVIDERS;

    #[test]
    fn configured_provider_marks_render_in_light_and_dark() {
        for id in CONFIGURABLE_PROVIDERS {
            assert!(ProviderIcon::slot(id).is_some(), "missing artwork for {id}");
        }
        for (id, svg) in ART {
            let light = rasterize(svg, false).unwrap();
            let dark = rasterize(svg, true).unwrap();
            assert!(
                light.bytes().chunks_exact(4).any(|pixel| pixel[3] > 0),
                "blank artwork for {id}"
            );
            assert_eq!(
                light.bytes() != dark.bytes(),
                svg.contains("currentColor"),
                "{id}"
            );
        }
        assert_eq!(
            ProviderIcon::slot("codex-agent"),
            ProviderIcon::slot("codex-cli")
        );
        assert_ne!(
            ProviderIcon::slot("claude-code-agent"),
            ProviderIcon::slot("claude")
        );
        assert!(ProviderIcon::slot("custom-provider").is_none());
    }
}
