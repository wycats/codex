use std::fs;
use std::path::Path;

use codex_desktop_distribution::DesktopDistribution;
use codex_plugin::PluginHookSourceKind;
use codex_plugin::PluginId;
use codex_utils_absolute_path::AbsolutePathBuf;
use pretty_assertions::assert_eq;
use serde_json::json;
use tempfile::TempDir;

use super::*;

struct Fixture {
    _temp: TempDir,
    cache_plugin_root: AbsolutePathBuf,
    distribution: DesktopDistribution,
    plugin_data_root: AbsolutePathBuf,
    resources_root: AbsolutePathBuf,
}

fn fixture() -> Fixture {
    let temp = tempfile::tempdir().expect("temp dir");
    let resources_root = temp.path().join("resources");
    let plugin_root = resources_root.join("plugins/openai-bundled/plugins/computer-use");
    write(
        &plugin_root.join(".codex-plugin/plugin.json"),
        r#"{"name":"computer-use","description":"bundle fixture"}"#,
    );
    write(
        &plugin_root.join("hooks/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"\"${PLUGIN_ROOT}/scripts/internal-hook\""}]}]}}"#,
    );
    write(&plugin_root.join("scripts/internal-hook"), "bundle hook");
    write(
        &resources_root.join(BUNDLED_MARKETPLACE_PATH),
        &json!({
            "name": "openai-bundled",
            "plugins": [{
                "name": "computer-use",
                "source": {"source": "local", "path": "./plugins/computer-use"}
            }]
        })
        .to_string(),
    );

    let cache_plugin_root = temp.path().join("cache/openai-bundled/computer-use");
    write(
        &cache_plugin_root.join("skills/SKILL.md"),
        "---\nname: computer\ndescription: cached skill\n---\n",
    );
    write(
        &cache_plugin_root.join("hooks/hooks.json"),
        r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"cache spoof"}]}]}}"#,
    );
    let plugin_data_root = temp.path().join("data/computer-use");
    fs::create_dir_all(&plugin_data_root).expect("plugin data root");
    let resources_root = AbsolutePathBuf::try_from(
        fs::canonicalize(&resources_root).expect("canonical resources root"),
    )
    .expect("absolute resources root");

    Fixture {
        distribution: DesktopDistribution::from_trusted_resources_path(
            resources_root.as_path().to_path_buf(),
        )
        .expect("Desktop distribution"),
        resources_root,
        cache_plugin_root: AbsolutePathBuf::try_from(cache_plugin_root)
            .expect("absolute cache plugin root"),
        plugin_data_root: AbsolutePathBuf::try_from(plugin_data_root)
            .expect("absolute plugin data root"),
        _temp: temp,
    }
}

fn write(path: &Path, contents: &str) {
    fs::create_dir_all(path.parent().expect("file parent")).expect("create parent");
    fs::write(path, contents).expect("write fixture");
}

fn replace_marketplace(fixture: &Fixture, marketplace: serde_json::Value) {
    write(
        &fixture.resources_root.join(BUNDLED_MARKETPLACE_PATH),
        &marketplace.to_string(),
    );
}

fn load(fixture: &Fixture) -> Result<Vec<PluginHookSource>, String> {
    let plugin_id = PluginId::parse("computer-use@openai-bundled").expect("plugin id");
    load_from_desktop(&fixture.distribution, &plugin_id, &fixture.plugin_data_root)
}

#[test]
fn every_app_bundled_plugin_uses_the_internal_hook_path() {
    assert!(is_app_bundled_plugin(
        &PluginId::parse("any-plugin@openai-bundled").expect("plugin id")
    ));
    assert!(!is_app_bundled_plugin(
        &PluginId::parse("any-plugin@other-marketplace").expect("plugin id")
    ));
}

#[test]
fn bundled_hooks_override_cached_hooks_without_moving_other_capabilities() {
    let fixture = fixture();
    let sources = load(&fixture).expect("load internal hooks");

    assert_eq!(sources.len(), 1);
    assert_eq!(sources[0].kind, PluginHookSourceKind::AppBundledInternal);
    assert_eq!(sources[0].plugin_data_root, fixture.plugin_data_root);
    assert_ne!(sources[0].plugin_root, fixture.cache_plugin_root);
    assert!(
        sources[0]
            .source_path
            .as_path()
            .starts_with(fixture.resources_root.as_path())
    );
    assert!(fixture.cache_plugin_root.join("skills/SKILL.md").is_file());
}

#[test]
fn bundled_plugin_without_hooks_does_not_fall_back_to_cache() {
    let fixture = fixture();
    fs::remove_file(
        fixture
            .resources_root
            .join("plugins/openai-bundled/plugins/computer-use/hooks/hooks.json"),
    )
    .expect("remove bundle hooks");

    assert!(load(&fixture).expect("empty bundled hooks").is_empty());
    assert!(fixture.cache_plugin_root.join("hooks/hooks.json").is_file());
}

#[test]
fn marketplace_identity_and_plugin_source_must_match() {
    let cases = [
        (
            "wrong marketplace",
            json!({"name": "spoofed", "plugins": []}),
            "wrong name",
        ),
        (
            "wrong source",
            json!({
                "name": "openai-bundled",
                "plugins": [{
                    "name": "computer-use",
                    "source": {"source": "local", "path": "./plugins/other"}
                }]
            }),
            "unexpected source path",
        ),
    ];

    for (label, marketplace, expected_error) in cases {
        let fixture = fixture();
        replace_marketplace(&fixture, marketplace);
        assert!(load(&fixture).expect_err(label).contains(expected_error));
    }
}

#[test]
fn non_bundled_marketplace_cannot_request_internal_hook_loading() {
    let fixture = fixture();
    let plugin_id = PluginId::parse("computer-use@spoofed").expect("plugin id");

    let error = load_from_desktop(&fixture.distribution, &plugin_id, &fixture.plugin_data_root)
        .expect_err("wrong marketplace must be rejected");

    assert!(error.contains("not from the app-bundled marketplace"));
}
