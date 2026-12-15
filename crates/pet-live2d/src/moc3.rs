//! Cubism 3/4/5 (`.moc3`) adapter.
//!
//! Neocari's [`neocari::assets::RuntimeModel`] exposes parameters, physics, pose and
//! meshes but no animation players, so this adapter owns motion playback,
//! expressions, blinking and breathing, and reproduces the frame order from
//! `examples/show_model.rs::advance_model_frame` (spec §2.3):
//!
//! ```text
//! reset_parameters → reset_part_opacities
//!   → drag/blink/breath overrides → motion tick/apply → expression tick/apply
//!   → apply_parameter_overrides → apply_physics(dt) → apply_pose(dt) → update_meshes
//! ```

use std::collections::{hash_map::Entry, HashMap};
use std::path::{Path, PathBuf};

use neocari::assets::{
    load_model_runtime, load_model_runtime_without_textures, DecodedTexture, RuntimeModel,
};
use neocari::expression::{load_expression, ExpressionManager};
use neocari::json::Expression3;
use neocari::moc3::Moc3DrawableMesh;
use neocari::motion::{load_motion, MotionPlayer};
use pet_config::ModelFormat;

use crate::blink::BlinkBreath;
use crate::transition::PoseTransition;
use crate::{Live2dError, ModelInfo};

/// Parameter ids used for cursor tracking on Bandori `.moc3` models.
const PARAM_ANGLE_X: &str = "ParamAngleX";
const PARAM_ANGLE_Y: &str = "ParamAngleY";
const PARAM_ANGLE_Z: &str = "ParamAngleZ";
const PARAM_BODY_ANGLE_X: &str = "ParamBodyAngleX";
const PARAM_EYE_BALL_X: &str = "ParamEyeBallX";
const PARAM_EYE_BALL_Y: &str = "ParamEyeBallY";
const PARAM_BREATH: &str = "ParamBreath";
const PARAM_MOUTH_OPEN_Y: &str = "ParamMouthOpenY";
/// Fallback eye ids when `model3.json` declares no `EyeBlink` group.
const FALLBACK_EYE_IDS: [&str; 2] = ["ParamEyeLOpen", "ParamEyeROpen"];
/// Maximum head yaw/pitch in degrees (matches Cubism's default parameter range).
const MAX_ANGLE_DEGREES: f32 = 30.0;

struct PlayingMotion {
    group: String,
    slot: usize,
}

/// Cubism 3+ model plus motion/expression/blink plumbing.
pub struct Moc3Adapter {
    model: RuntimeModel,
    model_dir: PathBuf,
    info: ModelInfo,
    face_height: Option<f32>,
    expression_paths: HashMap<String, PathBuf>,
    // Keep one player per visited file, including when groups share a clip.
    // An active slot avoids both cloning curves on replay and per-frame lookups.
    motion_slots: HashMap<PathBuf, usize>,
    motion_players: Vec<MotionPlayer>,
    expression_cache: HashMap<String, Expression3>,
    player: Option<PlayingMotion>,
    /// Cross-fades the pose across motion starts, ends and replacements.
    transition: PoseTransition,
    expressions: ExpressionManager,
    blink: BlinkBreath,
    tracking_indices: [Option<usize>; 6],
    eye_blink_indices: Vec<usize>,
    breath_index: Option<usize>,
    mouth_index: Option<usize>,
    view: (f32, f32),
    mouth_open: f32,
}

impl Moc3Adapter {
    /// Loads a `.model3.json` and indexes its motions and expressions.
    pub fn load(model_path: &Path) -> Result<Self, Live2dError> {
        Self::load_with_textures(model_path, true)
    }

    pub(crate) fn load_with_textures(
        model_path: &Path,
        decode_textures: bool,
    ) -> Result<Self, Live2dError> {
        let model = if decode_textures {
            load_model_runtime(model_path)
        } else {
            load_model_runtime_without_textures(model_path)
        }
        .map_err(|source| Live2dError::Load {
            path: model_path.display().to_string(),
            source,
        })?;
        let model_dir = model_path
            .parent()
            .ok_or_else(|| Live2dError::NoParent(model_path.display().to_string()))?
            .to_path_buf();

        let manifest = model.runtime().model();
        let motion_groups = manifest
            .motions()
            .iter()
            .filter(|(_, references)| !references.is_empty())
            .map(|(group, _)| group.clone())
            .collect();
        let mut expression_paths = HashMap::new();
        let mut expression_names = Vec::new();
        for reference in manifest.expressions() {
            expression_names.push(reference.name().to_owned());
            expression_paths.insert(
                reference.name().to_owned(),
                model_dir.join(reference.file()),
            );
        }

        let runtime = model.runtime();
        let canvas = runtime.canvas();
        let tracking_indices = [
            PARAM_ANGLE_X,
            PARAM_ANGLE_Y,
            PARAM_ANGLE_Z,
            PARAM_BODY_ANGLE_X,
            PARAM_EYE_BALL_X,
            PARAM_EYE_BALL_Y,
        ]
        .map(|id| runtime.parameter_index(id));
        let mut eye_ids = manifest
            .groups()
            .iter()
            .filter(|group| group.name().eq_ignore_ascii_case("EyeBlink"))
            .flat_map(|group| group.ids())
            .peekable();
        let eye_blink_indices = if eye_ids.peek().is_some() {
            eye_ids
                .filter_map(|id| runtime.parameter_index(id))
                .collect()
        } else {
            FALLBACK_EYE_IDS
                .iter()
                .filter_map(|id| runtime.parameter_index(id))
                .collect()
        };
        let breath_index = runtime.parameter_index(PARAM_BREATH);
        let mouth_index = runtime.parameter_index(PARAM_MOUTH_OPEN_Y);

        let info = ModelInfo {
            format: ModelFormat::Moc3,
            motion_groups,
            expression_names,
            texture_count: model.runtime().model().textures().len(),
            canvas_width: canvas.width() as f32,
            canvas_height: canvas.height() as f32,
        };

        let face_height = crate::framing::moc3_face_height(&model, &model_dir);
        let seed = pet_util::Rng::from_entropy().next_u64();
        Ok(Self {
            model,
            model_dir,
            info,
            face_height,
            expression_paths,
            motion_slots: HashMap::new(),
            motion_players: Vec::new(),
            expression_cache: HashMap::new(),
            player: None,
            transition: PoseTransition::default(),
            expressions: ExpressionManager::new(),
            blink: BlinkBreath::new(seed),
            tracking_indices,
            eye_blink_indices,
            breath_index,
            mouth_index,
            view: (0.0, 0.0),
            mouth_open: 0.0,
        })
    }

    /// Static model facts.
    pub fn info(&self) -> &ModelInfo {
        &self.info
    }

    /// Face height measured once in the neutral pose.
    pub fn face_height(&self) -> Option<f32> {
        self.face_height
    }

    /// Current meshes.
    pub fn meshes(&self) -> &[Moc3DrawableMesh] {
        self.model.runtime().meshes()
    }

    /// Decoded textures.
    pub fn textures(&self) -> &[DecodedTexture] {
        self.model.textures()
    }

    /// Transfers CPU texture pixels out of the runtime after GPU upload.
    pub fn take_textures(&mut self) -> Vec<DecodedTexture> {
        self.model.take_textures()
    }

    /// Advances one frame (see the module docs for the exact order).
    pub fn update(&mut self, delta_seconds: f32) -> bool {
        self.update_meshes_changed(delta_seconds).is_some()
    }

    pub(crate) fn update_meshes_changed(&mut self, delta_seconds: f32) -> Option<bool> {
        let delta = delta_seconds.clamp(0.0, 0.25);
        let blink = self.blink.tick(delta);

        let Self {
            model,
            player,
            transition,
            expressions,
            motion_players,
            tracking_indices,
            eye_blink_indices,
            view,
            mouth_open,
            breath_index,
            mouth_index,
            ..
        } = self;
        let runtime = model.runtime_mut();
        runtime.reset_parameters();
        runtime.reset_part_opacities();

        // Tracking / blink / breath / mouth go through the override channel so the
        // motion curves cannot fight them (spec §2.3: overrides are applied last).
        let tracking = [
            view.0 * MAX_ANGLE_DEGREES,
            view.1 * MAX_ANGLE_DEGREES,
            0.0,
            view.0 * MAX_ANGLE_DEGREES * 0.3,
            view.0,
            view.1,
        ];
        for (&index, value) in tracking_indices.iter().zip(tracking) {
            if let Some(index) = index {
                runtime.set_parameter_override_by_index(index, value);
            }
        }
        for &index in eye_blink_indices.iter() {
            runtime.set_parameter_override_by_index(index, blink.eye_open);
        }
        if let Some(index) = *breath_index {
            runtime.set_parameter_override_by_index(index, blink.breath);
        }
        if *mouth_open > 0.0 {
            if let Some(index) = *mouth_index {
                runtime.set_parameter_override_by_index(index, *mouth_open);
            }
        }

        let mut motion_ended = false;
        if let Some(playing) = player.as_ref() {
            let clip = &mut motion_players[playing.slot];
            clip.tick(delta);
            clip.apply(runtime);
            if clip.is_finished() {
                *player = None;
                motion_ended = true;
            }
        }

        expressions.tick(delta);
        expressions.apply(runtime);

        // Ease the pose that was on screen into the live one. This runs before the
        // overrides so drag/blink stay immediate, and before physics so the sway is
        // still simulated on the blended pose.
        if let Some(weight) = transition.advance(delta) {
            let parameter_count = runtime.parameter_values().len();
            for index in 0..parameter_count {
                let Some(live) = runtime.parameter_value_by_index(index) else {
                    continue;
                };
                let value = transition.blend_parameter(index, live, weight);
                runtime.set_parameter_by_index(index, value);
            }
            let part_count = runtime.part_count();
            for index in 0..part_count {
                let live = runtime.part_opacity_override_by_index(index);
                if let Some(value) = transition.blend_part_opacity(index, live, weight) {
                    runtime.set_part_opacity_by_index(index, value);
                }
            }
        }

        runtime.apply_parameter_overrides();
        runtime.apply_physics(delta);
        runtime.apply_pose(delta);

        let Some(changed) = runtime.update_meshes_if_needed() else {
            tracing::warn!("moc3 mesh rebuild failed");
            return None;
        };

        // A clip that ended on its own keeps its final pose for this frame; start
        // the fade from there so dropping the player cannot snap to the default.
        if motion_ended {
            begin_pose_fade(transition, model);
        }
        Some(changed)
    }

    /// Plays the first motion of a group.
    ///
    /// The pose on screen is kept as the source of a short cross-fade, so
    /// replacing a running clip never snaps.
    pub fn play_motion(&mut self, group: &str) -> bool {
        let Some(reference) = self
            .model
            .runtime()
            .model()
            .motions()
            .get(group)
            .and_then(|files| files.first())
        else {
            tracing::warn!(group, "unknown moc3 motion group");
            return false;
        };
        let path = self.model_dir.join(reference.file());
        let slot = match self.motion_slots.entry(path) {
            Entry::Occupied(entry) => *entry.get(),
            Entry::Vacant(entry) => {
                let motion = match load_motion(entry.key()) {
                    Ok(motion) => motion,
                    Err(error) => {
                        tracing::warn!(group, path = %entry.key().display(), %error, "failed to load motion");
                        return false;
                    }
                };
                let slot = self.motion_players.len();
                self.motion_players.push(MotionPlayer::new_once(motion));
                entry.insert(slot);
                slot
            }
        };
        self.begin_pose_fade();
        self.motion_players[slot].restart();
        self.player = Some(PlayingMotion {
            group: group.to_owned(),
            slot,
        });
        true
    }

    /// Cross-fade length for motion changes, in seconds.
    pub fn motion_fade_seconds(&self) -> f32 {
        self.transition.duration()
    }

    /// Replaces the cross-fade length; `0.0` restores instant switching.
    pub fn set_motion_fade_seconds(&mut self, seconds: f32) {
        self.transition.set_duration(seconds);
    }

    /// Whether a motion change is currently being cross-faded.
    pub fn is_transitioning(&self) -> bool {
        self.transition.is_active()
    }

    /// Captures the current pose as the source of the next cross-fade.
    fn begin_pose_fade(&mut self) {
        begin_pose_fade(&mut self.transition, &self.model);
    }

    /// Plays an expression by name.
    pub fn play_expression(&mut self, name: &str) -> bool {
        let Some(path) = self.expression_paths.get(name) else {
            tracing::warn!(name, "unknown moc3 expression");
            return false;
        };
        let expression = match self.expression_cache.get(name) {
            Some(expression) => expression.clone(),
            None => match load_expression(path) {
                Ok(expression) => {
                    self.expression_cache
                        .insert(name.to_owned(), expression.clone());
                    expression
                }
                Err(error) => {
                    tracing::warn!(name, path = %path.display(), %error, "failed to load expression");
                    return false;
                }
            },
        };
        self.expressions.play(expression);
        true
    }

    /// Fades every active expression out.
    pub fn clear_expression(&mut self) {
        self.expressions.stop_all();
    }

    /// Number of expressions still being blended (including fading ones).
    pub fn active_expression_count(&self) -> usize {
        self.expressions.active_expression_count()
    }

    /// Return to the base pose without cancelling a separate expression.
    pub fn stop_motion(&mut self) {
        if self.player.take().is_some() {
            self.begin_pose_fade();
        }
    }

    /// Stops motions and expressions, fading the current pose out.
    pub fn stop_motions(&mut self) {
        self.begin_pose_fade();
        self.player = None;
        self.expressions.stop_all();
    }

    /// Whether the running motion finished (no motion counts as finished).
    pub fn is_motion_finished(&self) -> bool {
        self.player.is_none()
    }

    /// Group currently playing.
    pub fn active_motion_group(&self) -> Option<&str> {
        self.player.as_ref().map(|playing| playing.group.as_str())
    }

    /// Drag target in normalized coordinates.
    pub fn set_drag(&mut self, x: f32, y: f32) {
        self.view = (x.clamp(-1.0, 1.0), y.clamp(-1.0, 1.0));
    }

    /// Automatic blink toggle.
    pub fn set_auto_blink(&mut self, enabled: bool) {
        self.blink.set_enabled(enabled);
    }

    /// Automatic breath toggle.
    pub fn set_auto_breath(&mut self, enabled: bool) {
        self.blink.set_breath_enabled(enabled);
    }

    /// One-shot mouth opening.
    pub fn set_mouth_open(&mut self, value: f32) {
        self.mouth_open = value.clamp(0.0, 1.0);
    }

    /// Bandori `.moc3` assets ship no `HitAreas`, so region detection uses
    /// coordinates only (spec §2.4 item 5).
    pub fn hit_test_area(&mut self, _x: f32, _y: f32) -> Option<String> {
        None
    }

    /// Folder containing the model file.
    pub fn model_dir(&self) -> &Path {
        &self.model_dir
    }

    /// Access to the raw Neocari runtime (tests, diagnostics).
    pub fn runtime(&self) -> &RuntimeModel {
        &self.model
    }
}

/// Snapshots the visible pose (parameters and part opacities) for a cross-fade.
fn begin_pose_fade(transition: &mut PoseTransition, model: &RuntimeModel) {
    let runtime = model.runtime();
    let part_opacities =
        (0..runtime.part_count()).map(|index| runtime.part_opacity_override_by_index(index));
    transition.begin_with_parts(runtime.parameter_values(), part_opacities);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_restarts_the_same_cached_motion_after_switch_and_stop() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../vendor/neocari/assets/models/Wanko/Wanko.model3.json");
        let mut model = Moc3Adapter::load_with_textures(&path, false).unwrap();
        assert!(model.play_motion("Idle"));
        let idle = model.player.as_ref().unwrap().slot;
        let curves = model.motion_players[idle].motion().curves().as_ptr();
        assert!(model.update(0.1));
        assert_eq!(model.motion_players[idle].time(), 0.1);
        assert!(!model.play_motion("Missing"));
        assert_eq!(model.active_motion_group(), Some("Idle"));
        assert!(model.play_motion("TapBody"));
        model.stop_motions();
        assert!(model.is_motion_finished());
        assert!(model.play_motion("Idle"));
        assert_eq!(model.player.as_ref().unwrap().slot, idle);
        assert_eq!(model.motion_players.len(), 2);
        assert_eq!(
            model.motion_players[idle].motion().curves().as_ptr(),
            curves
        );
        assert_eq!(model.motion_players[idle].time(), 0.0);
    }
}
