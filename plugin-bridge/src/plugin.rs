use anyhow::{Context, Result};
use jni::JavaVM;
use std::collections::HashMap;

use std::sync::Arc;
use tracing::{error, info, warn};

use super::events::EventBus;
use super::java_plugin::JavaPlugin;
use super::jvm::JvmManager;

pub fn validate_and_sanitize_path(
    base_dir: &std::path::Path,
    path: &std::path::Path,
) -> Result<std::path::PathBuf> {
    // 1. Check for parent directory components (e.g. `..`) to prevent path traversal attempts.
    if path
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        anyhow::bail!("Path traversal attempt detected: contains parent directory components");
    }

    // 2. Resolve the path. If it's relative, join it to the base directory.
    let resolved = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base_dir.join(path)
    };

    // 3. To handle symlinks and resolve everything, if the path (or its closest existing parent) exists,
    // we can canonicalize it. Let's find the closest parent directory that exists.
    let mut ancestor = resolved.as_path();
    while !ancestor.exists() {
        if let Some(parent) = ancestor.parent() {
            ancestor = parent;
        } else {
            break;
        }
    }

    let canonical_ancestor = if ancestor.exists() {
        std::fs::canonicalize(ancestor)?
    } else {
        std::fs::canonicalize(base_dir)?
    };

    // Check if the canonical ancestor starts with the canonical base directory.
    let canonical_base = std::fs::canonicalize(base_dir)?;
    if !canonical_ancestor.starts_with(&canonical_base) {
        anyhow::bail!("Path traversal detected: resolved path escapes the allowed base directory");
    }

    // Also verify that the final path (which may not exist yet) resolves to something inside base_dir.
    if let Ok(rel) = resolved.strip_prefix(ancestor) {
        if rel
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            anyhow::bail!("Path traversal attempt detected in relative path component");
        }
        let final_path = if rel.as_os_str().is_empty() {
            canonical_ancestor
        } else {
            canonical_ancestor.join(rel)
        };
        if !final_path.starts_with(&canonical_base) {
            anyhow::bail!("Path traversal detected: final path escapes the allowed base directory");
        }
        Ok(final_path)
    } else {
        anyhow::bail!("Failed to resolve path relative to ancestor");
    }
}

#[derive(Debug, Clone)]
pub struct PluginMeta {
    pub name: String,
    pub version: String,
    pub description: String,
    pub main_class: String,
}

pub trait Plugin: Send + Sync {
    fn meta(&self) -> &PluginMeta;
    fn on_enable(&self, event_bus: &EventBus) -> Result<()>;
    fn on_disable(&self) -> Result<()>;
}

pub struct PluginManager {
    plugins: HashMap<String, Box<dyn Plugin>>,
    event_bus: Arc<EventBus>,
    jvm: Option<&'static JavaVM>,
}

impl PluginManager {
    pub fn new(event_bus: Arc<EventBus>) -> Self {
        Self {
            plugins: HashMap::new(),
            event_bus,
            jvm: None,
        }
    }

    fn ensure_jvm(&mut self, classpath_entries: &[&str]) -> Result<&'static JavaVM> {
        if let Some(jvm) = self.jvm {
            return Ok(jvm);
        }
        let jvm = JvmManager::initialize(classpath_entries)?;
        self.jvm = Some(jvm);
        Ok(jvm)
    }
    pub fn discover_and_load(&mut self, plugin_dir: &str) -> Result<usize> {
        let current_dir =
            std::env::current_dir().context("Failed to get current working directory")?;
        let canonical_current = std::fs::canonicalize(&current_dir)?;

        // 1. Lexical Check
        if plugin_dir.contains("..") {
            return Err(anyhow::anyhow!(
                "Path traversal attempt detected in plugin directory: {}",
                plugin_dir
            ));
        }

        let path = std::path::Path::new(plugin_dir);

        // 2. Component Validation
        if path
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
        {
            return Err(anyhow::anyhow!(
                "Path traversal attempt detected in plugin directory: {}",
                plugin_dir
            ));
        }

        // 3. Resolve Path
        let resolved = if path.is_absolute() {
            path.to_path_buf()
        } else {
            canonical_current.join(path)
        };

        // 4. Prefix and Strip-Prefix check on resolved path
        if !resolved.starts_with(&canonical_current) {
            return Err(anyhow::anyhow!(
                "Path traversal detected: resolved path escapes base directory"
            ));
        }
        let rel_resolved = resolved.strip_prefix(&canonical_current).map_err(|_| {
            anyhow::anyhow!("Path traversal detected: resolved path escapes base directory")
        })?;
        let safe_resolved = canonical_current.join(rel_resolved);

        if std::fs::metadata(&safe_resolved).is_err() {
            info!(
                "Plugin directory does not exist: {}, creating it",
                safe_resolved.display()
            );
            std::fs::create_dir_all(&safe_resolved)?;
        }

        let canonical_dir = std::fs::canonicalize(&safe_resolved).with_context(|| {
            format!(
                "Failed to canonicalize plugin directory: {}",
                safe_resolved.display()
            )
        })?;

        // 5. Prefix and Strip-Prefix check on canonicalized path
        if !canonical_dir.starts_with(&canonical_current) {
            return Err(anyhow::anyhow!(
                "Path traversal detected: canonical path escapes base directory"
            ));
        }
        let rel_canonical = canonical_dir
            .strip_prefix(&canonical_current)
            .map_err(|_| {
                anyhow::anyhow!("Path traversal detected: canonical path escapes base directory")
            })?;
        let safe_canonical_dir = canonical_current.join(rel_canonical);

        let mut jar_paths = Vec::new();
        for entry in std::fs::read_dir(&safe_canonical_dir)? {
            let entry = entry?;
            let file_path = entry.path();
            if file_path.extension().and_then(|e| e.to_str()) == Some("jar") {
                if file_path.to_string_lossy().contains("..") {
                    return Err(anyhow::anyhow!(
                        "Path traversal attempt detected in plugin file name"
                    ));
                }

                let canonical_file = std::fs::canonicalize(&file_path).with_context(|| {
                    format!(
                        "Failed to canonicalize plugin file: {}",
                        file_path.display()
                    )
                })?;

                if !canonical_file.starts_with(&safe_canonical_dir) {
                    return Err(anyhow::anyhow!(
                        "Path traversal detected! Plugin file {} is outside plugin directory {}",
                        canonical_file.display(),
                        safe_canonical_dir.display()
                    ));
                }
                let rel_file = canonical_file
                    .strip_prefix(&safe_canonical_dir)
                    .map_err(|_| {
                        anyhow::anyhow!(
                            "Path traversal detected: plugin file is outside plugin directory"
                        )
                    })?;
                let safe_file = safe_canonical_dir.join(rel_file);

                info!("Found plugin JAR: {}", safe_file.display());
                jar_paths.push(safe_file);
            }
        }

        if jar_paths.is_empty() {
            info!("No plugin JARs found in {}", canonical_dir.display());
            return Ok(0);
        }

        let classpath_strs: Vec<String> = jar_paths
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect();
        let classpath_refs: Vec<&str> = classpath_strs.iter().map(|s| s.as_str()).collect();

        let jvm = match self.ensure_jvm(&classpath_refs) {
            Ok(jvm) => jvm,
            Err(e) => {
                error!("Failed to initialize JVM: {e}");
                warn!("Falling back to discovery-only mode — Java plugins will not be loaded");
                info!(
                    "Discovered {} plugin JAR(s) in {plugin_dir} (JVM unavailable)",
                    jar_paths.len()
                );
                return Ok(jar_paths.len());
            }
        };

        let mut count = 0;
        for jar_path in &jar_paths {
            match JavaPlugin::new(jvm, jar_path) {
                Ok(plugin) => {
                    let plugin_box: Box<dyn Plugin> = Box::new(plugin);
                    match self.register_plugin(plugin_box) {
                        Ok(()) => count += 1,
                        Err(e) => {
                            error!("Failed to enable plugin from {}: {e}", jar_path.display());
                        }
                    }
                }
                Err(e) => {
                    warn!("Skipping malformed plugin {}: {e}", jar_path.display());
                }
            }
        }

        info!(
            "Loaded {count}/{} plugin(s) from {plugin_dir}",
            jar_paths.len()
        );
        Ok(count)
    }

    pub fn register_plugin(&mut self, plugin: Box<dyn Plugin>) -> Result<()> {
        let name = plugin.meta().name.clone();
        info!("Enabling plugin: {name} v{}", plugin.meta().version);
        plugin.on_enable(&self.event_bus)?;
        self.plugins.insert(name, plugin);
        Ok(())
    }

    pub fn disable_plugin(&mut self, name: &str) -> Result<()> {
        if let Some(plugin) = self.plugins.remove(name) {
            info!("Disabling plugin: {name}");
            plugin.on_disable()?;
            self.event_bus.unregister_plugin(name);
        }
        Ok(())
    }

    pub fn disable_all(&mut self) -> Result<()> {
        let names: Vec<_> = self.plugins.keys().cloned().collect();
        for name in names {
            self.disable_plugin(&name)?;
        }
        if self.jvm.is_some() {
            JvmManager::shutdown();
            self.jvm = None;
        }
        Ok(())
    }

    pub fn loaded_plugins(&self) -> Vec<&PluginMeta> {
        self.plugins.values().map(|p| p.meta()).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestPlugin {
        meta: PluginMeta,
    }

    impl Plugin for TestPlugin {
        fn meta(&self) -> &PluginMeta {
            &self.meta
        }

        fn on_enable(&self, _event_bus: &EventBus) -> Result<()> {
            Ok(())
        }

        fn on_disable(&self) -> Result<()> {
            Ok(())
        }
    }

    #[test]
    fn test_register_and_disable_plugin() {
        let event_bus = Arc::new(EventBus::new());
        let mut manager = PluginManager::new(event_bus);

        let plugin = Box::new(TestPlugin {
            meta: PluginMeta {
                name: "TestPlugin".to_string(),
                version: "1.0.0".to_string(),
                description: "A test plugin".to_string(),
                main_class: "com.test.TestPlugin".to_string(),
            },
        });

        manager.register_plugin(plugin).unwrap();
        assert_eq!(manager.loaded_plugins().len(), 1);

        manager.disable_plugin("TestPlugin").unwrap();
        assert_eq!(manager.loaded_plugins().len(), 0);
    }
}
