use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::Path;
use std::sync::LazyLock;

use gpui::{AnyElement, Context};
use hisyocode_core::sidebar_plugins::{self, PluginDescriptor};

use super::{hermes, RootView, Theme};
use crate::ui::ProviderAsset;

pub(crate) trait NativePlugin: Sync {
    fn id(&self) -> &'static str;
    fn descriptor(&self) -> PluginDescriptor;
    fn logo(&self) -> Option<&'static ProviderAsset> {
        None
    }
    fn start(&self, _root: &mut RootView, _home: &Path, _cx: &mut Context<RootView>) {}
    fn enabled(&self, root: &RootView) -> bool;
    fn toggle(&self, root: &mut RootView) -> Result<(), String>;
    fn select(&self, root: &mut RootView) -> Result<(), String>;
    fn render_sidebar(
        &self,
        root: &RootView,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> AnyElement;
    fn render_settings(
        &self,
        root: &RootView,
        theme: Theme,
        cx: &mut Context<RootView>,
    ) -> AnyElement;
    fn secret_field(&self, _key: &str) -> bool {
        false
    }
    fn field_text<'a>(&self, root: &'a RootView, key: &str) -> &'a str;
    fn set_field_text(&self, root: &mut RootView, key: &str, text: String);
    fn submit_field(&self, root: &mut RootView, key: &str) -> Result<(), String>;
}

// A path on an entry declares its flat module and registers its plugin together.
macro_rules! native_plugins {
    ($($(#[path = $path:literal])? $module:ident::$plugin:ident),* $(,)?) => {
        $($(#[path = $path] mod $module;)?)*
        pub(crate) const NATIVE_PLUGINS: &[&dyn NativePlugin] = &[$(&$module::$plugin),*];
    };
}

native_plugins! {
    hermes::HermesPlugin,
    #[path = "notion_plugin.rs"] notion_plugin::NotionPlugin,
}

pub(crate) fn native_plugin(id: &str) -> Option<&'static dyn NativePlugin> {
    NATIVE_PLUGINS
        .iter()
        .copied()
        .find(|plugin| plugin.id() == id)
}

pub(crate) fn builtins() -> &'static [PluginDescriptor] {
    static BUILTINS: LazyLock<Vec<PluginDescriptor>> = LazyLock::new(|| {
        let mut descriptors: Vec<_> = NATIVE_PLUGINS
            .iter()
            .map(|plugin| plugin.descriptor())
            .chain(sidebar_plugins::builtins())
            .collect();
        descriptors.sort_by_key(|desc| sidebar_plugins::builtin_plugin_order(&desc.id));
        descriptors
    });
    &BUILTINS
}

#[derive(Default)]
pub(crate) struct NativeState(HashMap<TypeId, Box<dyn Any>>);

impl NativeState {
    pub(crate) fn get<T: 'static>(&self) -> Option<&T> {
        self.0.get(&TypeId::of::<T>())?.downcast_ref()
    }

    pub(crate) fn get_mut<T: Default + 'static>(&mut self) -> &mut T {
        self.0
            .entry(TypeId::of::<T>())
            .or_insert_with(|| Box::<T>::default())
            .downcast_mut()
            .expect("native plugin state type")
    }
}
