use gpui::{AnyElement, App, Window};

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PluginSlot {
    Left,
    Center,
    Right,
}

#[allow(dead_code)]
pub trait BarPlugin: 'static {
    fn id(&self) -> &'static str;
    fn name(&self) -> &'static str;
    fn slot(&self) -> PluginSlot;
    fn render(&self, window: &mut Window, cx: &mut App) -> AnyElement;
}

#[derive(Default)]
pub struct PluginRegistry {
    plugins: Vec<Box<dyn BarPlugin>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    #[allow(dead_code)]
    pub fn register(&mut self, plugin: impl BarPlugin) {
        self.plugins.push(Box::new(plugin));
    }

    pub fn render_slot(
        &self,
        slot: PluginSlot,
        window: &mut Window,
        cx: &mut App,
    ) -> Vec<AnyElement> {
        self.plugins
            .iter()
            .filter(|p| p.slot() == slot)
            .map(|p| p.render(window, cx))
            .collect()
    }
}
