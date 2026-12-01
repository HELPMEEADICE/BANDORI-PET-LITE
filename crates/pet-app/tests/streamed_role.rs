//! Exercises native role creation and transactional costume swaps on software Vulkan.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::Path;
use std::sync::Arc;

use pet_app::role::{Role, RoleError};
use pet_assets::ModelCache;
use pet_config::{Config, ModelEntry, ModelFormat, Paths};
use pet_input::hit::AlphaTexture;
use pet_live2d::ModelHandle;
use winit::application::ApplicationHandler;
use winit::event::WindowEvent;
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::x11::EventLoopBuilderExtX11;
use winit::window::WindowId;

struct Scenario {
    completed: bool,
}

impl ApplicationHandler for Scenario {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::with_root(dir.path());
        fs::create_dir_all(paths.models()).unwrap();
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../../vendor/neocari/assets/models/Wanko");
        let file = fs::File::create(paths.models().join("fixture.zst")).unwrap();
        let mut archive = tar::Builder::new(zstd::Encoder::new(file, 1).unwrap());
        archive.append_dir_all("Wanko", source).unwrap();
        archive.into_inner().unwrap().finish().unwrap();

        let cache = ModelCache::new(dir.path().join("cache"), paths.models());
        let entry = ModelEntry::new(
            "Wanko",
            "original",
            "models/fixture.zst::Wanko/Wanko.model3.json",
            ModelFormat::Moc3,
        );
        let config = Config {
            live2d_scale: 50,
            ..Config::default()
        };
        let resolved = cache.resolve(&entry.path).unwrap();
        let eager_alpha: Vec<_> = ModelHandle::load(&resolved.model_path)
            .unwrap()
            .take_textures()
            .into_iter()
            .map(AlphaTexture::from)
            .collect();
        assert_eq!(eager_alpha.len(), 1);

        let mut role = Role::create(event_loop, &entry, &config, &paths, &cache, None).unwrap();
        assert!(
            role.textures.as_slice() == eager_alpha.as_slice(),
            "initial atlas alpha changed"
        );
        assert!(role.model.textures().is_empty());
        assert!(role.drawable_count() > 0);
        let window = role.window.id();
        let original_alpha = Arc::clone(&role.textures);
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&fs::read(&resolved.model_path).unwrap()).unwrap();
        manifest["FileReferences"]["Textures"]
            .as_array_mut()
            .unwrap()
            .push("extra.png".into());
        fs::write(&resolved.model_path, serde_json::to_vec(&manifest).unwrap()).unwrap();
        let mut replacement = entry.clone();
        replacement.costume = "two-atlases".to_owned();

        // The first atlas was already uploaded when the second decode failed.
        let error = role.swap_model(&replacement, &cache, &config).unwrap_err();
        assert!(matches!(error, RoleError::Model(_)), "{error}");
        assert!(error.to_string().contains("extra.png"), "{error}");
        assert_eq!(role.entry, entry);
        assert!(Arc::ptr_eq(&role.textures, &original_alpha));
        assert_eq!(role.model_gpu.texture_count(), 1);
        role.advance_model(1.0 / 60.0);
        assert!(role.render());

        let extra = image::RgbaImage::from_pixel(4, 4, image::Rgba([67, 80, 210, 91]));
        extra.save(resolved.costume_dir.join("extra.png")).unwrap();
        let expected_extra =
            AlphaTexture::from(neocari::assets::DecodedTexture::new(4, 4, extra.into_raw()));
        role.swap_model(&replacement, &cache, &config).unwrap();
        assert_eq!(role.window.id(), window);
        assert_eq!(role.costume, replacement.costume);
        assert_eq!(role.info().texture_count, 2);
        assert_eq!(role.model_gpu.texture_count(), 2);
        assert!(role.model.textures().is_empty());
        assert_eq!(role.textures.len(), 2);
        assert!(
            role.textures[0] == eager_alpha[0],
            "first atlas alpha changed"
        );
        assert_eq!(role.textures[1], expected_extra);
        role.advance_model(1.0 / 60.0);
        assert!(role.render());
        self.completed = true;
        event_loop.exit();
    }

    fn window_event(&mut self, _: &ActiveEventLoop, _: WindowId, _: WindowEvent) {}
}

#[test]
#[ignore = "requires an isolated X11 server with a GPU or software Vulkan"]
fn streamed_atlases_preserve_role_across_failed_swap_and_retry() {
    let mut builder = EventLoop::builder();
    builder.with_x11().with_any_thread(true);
    let mut scenario = Scenario { completed: false };
    builder.build().unwrap().run_app(&mut scenario).unwrap();
    assert!(scenario.completed);
}
