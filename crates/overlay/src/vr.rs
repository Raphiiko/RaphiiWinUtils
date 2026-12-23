//! The SteamVR side: the overlay, where it floats, and where the controllers point.

use std::{f32::consts::TAU, ffi::c_void, fs, path::Path, time::Duration};

use anyhow::{Context as _, Result};
use nalgebra::{Isometry3, Matrix3, Rotation3, Translation3, UnitQuaternion, Vector3};
use raphii_openvr_rs::{
    Context, TrackedDeviceIndex,
    input::{ActionHandle, ActionSetHandle, ActiveActionSet, InputValueHandle},
    overlay::OverlayHandle,
    pose::Matrix3x4,
    raw,
};

use crate::{
    layout,
    pointer::{Hand, Position},
};

const OVERLAY_KEY: &str = "raphii.winutils.doorbell";
const SORT_ORDER: u32 = 160;

// Placement, in the head's own frame, so the card is upright for a user who lies down too.
const DISTANCE_M: f32 = 0.78;
const DROP_M: f32 = 0.16;
const TILT: f32 = -8.0 / 360.0 * TAU;
const WIDTH_M: f32 = 0.46;
/// The card covers about 63% of the way to its target in this many seconds.
const FOLLOW_TAU_S: f32 = 0.27;
/// How far below its place the card starts when it appears.
const RISE_M: f32 = 0.035;
/// Controllers point this far below the forward axis of their pose, as in OyasumiVR.
const POINTER_PITCH: f32 = -32.9 / 360.0 * TAU;

const INPUT_FILES: [(&str, &str); 5] = [
    ("actions.json", include_str!("../assets/input/actions.json")),
    (
        "knuckles.json",
        include_str!("../assets/input/knuckles.json"),
    ),
    (
        "oculus_touch.json",
        include_str!("../assets/input/oculus_touch.json"),
    ),
    (
        "vive_controller.json",
        include_str!("../assets/input/vive_controller.json"),
    ),
    (
        "frame_controller.json",
        include_str!("../assets/input/frame_controller.json"),
    ),
];
const OPENVR_DLL: &[u8] = include_bytes!("../assets/openvr_api.dll");

struct Click {
    set: ActionSetHandle,
    action: ActionHandle,
    hands: [InputValueHandle; 2],
}

pub struct Vr {
    context: Context,
    overlay: OverlayHandle,
    /// `None` when SteamVR refused the bindings. The card then shows but cannot be clicked.
    click: Option<Click>,
    pose: Option<Isometry3<f32>>,
    visible: bool,
}

impl Vr {
    /// Connects to a running SteamVR. SteamVR and the OpenVR library read their files from
    /// `files_dir`.
    pub fn connect(files_dir: &Path) -> Result<Self> {
        let dll = files_dir.join("openvr_api.dll");
        write_if_changed(&dll, OPENVR_DLL)?;
        for (name, text) in INPUT_FILES {
            write_if_changed(&files_dir.join(name), text.as_bytes())?;
        }
        // SAFETY: this is Valve's library, and nothing else in the process uses OpenVR.
        let context = unsafe {
            Context::init_from_path(&dll, raw::EVRApplicationType::VRApplication_Background)
        }?;
        let overlays = context.overlays();
        let overlay = overlays.create_overlay(OVERLAY_KEY, "Doorbell")?;
        overlays.set_sort_order(overlay, SORT_ORDER)?;
        overlays.set_flag(overlay, raw::VROverlayFlags::IsPremultiplied, true)?;
        let click = bind_click(&context, &files_dir.join("actions.json"))
            .inspect_err(|error| eprintln!("The card cannot be clicked: {error:#}"))
            .ok();
        Ok(Self {
            context,
            overlay,
            click,
            pose: None,
            visible: false,
        })
    }

    /// The DXGI index of the GPU that SteamVR renders on.
    pub fn adapter(&self) -> Option<u32> {
        self.context.system().get_dxgi_output_info().ok().flatten()
    }

    /// Whether SteamVR asked its apps to leave.
    pub fn quitting(&self) -> bool {
        while let Ok(Some(event)) = self.context.system().poll_next_event() {
            if event.is(raw::EVREventType::VREvent_Quit) {
                return true;
            }
        }
        false
    }

    pub fn shutdown(&self) {
        self.context.shutdown();
    }

    /// Shows `texture`, which must stay alive during the call.
    pub fn submit(&mut self, texture: *mut c_void) -> Result<()> {
        let texture = raw::Texture_t {
            handle: texture,
            eType: raw::ETextureType::TextureType_DirectX,
            eColorSpace: raw::EColorSpace::ColorSpace_Auto,
        };
        // SAFETY: the compositor owns this D3D11 texture on the adapter SteamVR named.
        unsafe { self.context.overlays().set_texture(self.overlay, &texture) }?;
        if !self.visible {
            self.context.overlays().set_visibility(self.overlay, true)?;
            self.visible = true;
        }
        Ok(())
    }

    pub fn hide(&mut self) -> Result<()> {
        self.visible = false;
        self.pose = None;
        self.context
            .overlays()
            .set_visibility(self.overlay, false)?;
        Ok(())
    }

    /// Moves the card towards its place in front of the head and returns where the hands point.
    /// `presence` runs from 0 (gone) to 1 (there). `hold` keeps the card where it is.
    pub fn update(&mut self, elapsed: Duration, presence: f32, hold: bool) -> Result<[Hand; 2]> {
        let system = self.context.system();
        let poses = system.get_device_to_absolute_tracking_pose(
            raw::ETrackingUniverseOrigin::TrackingUniverseStanding,
            0.0,
        )?;
        let head = &poses[0];
        let target = head
            .bPoseIsValid
            .then(|| placement(&isometry(&head.mDeviceToAbsoluteTracking.m)));
        self.pose = match (self.pose, target) {
            (Some(pose), Some(target)) if !hold => {
                let step = 1.0 - (-elapsed.as_secs_f32() / FOLLOW_TAU_S).exp();
                Some(pose.lerp_slerp(&target, step))
            }
            (pose, target) => pose.or(target),
        };
        let overlays = self.context.overlays();
        let Some(pose) = self.pose else {
            overlays.set_opacity(self.overlay, 0.0)?;
            return Ok(Default::default());
        };
        let risen = pose * Translation3::new(0.0, (presence - 1.0) * RISE_M, 0.0);
        overlays.set_transform_absolute(
            self.overlay,
            raw::ETrackingUniverseOrigin::TrackingUniverseStanding,
            &matrix(&risen),
        )?;
        overlays.set_opacity(self.overlay, presence)?;
        overlays.set_width(self.overlay, WIDTH_M * (0.94 + 0.06 * presence))?;

        let mut hands = [Hand::default(); 2];
        for (index, pose) in poses.iter().enumerate().skip(1) {
            if !pose.bPoseIsValid || !pose.bDeviceIsConnected {
                continue;
            }
            let hand = match system
                .get_controller_role_for_tracked_device_index(TrackedDeviceIndex(index as u32))?
            {
                raw::ETrackedControllerRole::TrackedControllerRole_LeftHand => 0,
                raw::ETrackedControllerRole::TrackedControllerRole_RightHand => 1,
                _ => continue,
            };
            let controller = isometry(&pose.mDeviceToAbsoluteTracking.m);
            hands[hand].at = aim(&controller, &risen).filter(|at| layout::on_card(*at));
        }
        if let Some(click) = &self.click {
            let input = self.context.input();
            input.update_actions(&[ActiveActionSet::new(click.set)])?;
            for (hand, source) in hands.iter_mut().zip(click.hands) {
                hand.trigger = input
                    .get_digital_action_data(click.action, source)
                    .is_ok_and(|data| data.0.bActive && data.0.bState);
            }
        }
        Ok(hands)
    }
}

fn bind_click(context: &Context, manifest: &Path) -> Result<Click> {
    let input = context.input();
    input
        .set_action_manifest(manifest)
        .context("SteamVR refused the action manifest")?;
    Ok(Click {
        set: input.get_action_set_handle("/actions/doorbell")?,
        action: input.get_action_handle("/actions/doorbell/in/click")?,
        hands: [
            input.get_input_source_handle("/user/hand/left")?,
            input.get_input_source_handle("/user/hand/right")?,
        ],
    })
}

fn write_if_changed(path: &Path, content: &[u8]) -> Result<()> {
    if fs::read(path).is_ok_and(|current| current == content) {
        return Ok(());
    }
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(path, content).with_context(|| format!("Could not write {}", path.display()))
}

/// Where the card belongs for a head pose.
fn placement(head: &Isometry3<f32>) -> Isometry3<f32> {
    let tilt = UnitQuaternion::from_axis_angle(&Vector3::x_axis(), TILT);
    head * Translation3::new(0.0, -DROP_M, -DISTANCE_M) * tilt
}

/// Where a controller points on the overlay, in texture pixels.
fn aim(controller: &Isometry3<f32>, overlay: &Isometry3<f32>) -> Option<Position> {
    let local = overlay.inv_mul(controller);
    let origin = local.translation.vector;
    let direction = local.rotation * Vector3::new(0.0, POINTER_PITCH.sin(), -POINTER_PITCH.cos());
    if origin.z <= 0.0 || direction.z >= -1e-4 {
        return None;
    }
    let hit = origin - direction * (origin.z / direction.z);
    let pixels_per_m = layout::WIDTH / WIDTH_M;
    Some((
        layout::WIDTH / 2.0 + hit.x * pixels_per_m,
        layout::HEIGHT / 2.0 - hit.y * pixels_per_m,
    ))
}

fn isometry(m: &[[f32; 4]; 3]) -> Isometry3<f32> {
    let rotation = Rotation3::from_matrix_unchecked(Matrix3::from_fn(|row, col| m[row][col]));
    Isometry3::from_parts(
        Translation3::new(m[0][3], m[1][3], m[2][3]),
        UnitQuaternion::from_rotation_matrix(&rotation),
    )
}

fn matrix(pose: &Isometry3<f32>) -> Matrix3x4 {
    let m = pose.to_homogeneous();
    Matrix3x4(std::array::from_fn(|row| {
        std::array::from_fn(|col| m[(row, col)])
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose(position: [f32; 3], yaw: f32, pitch: f32, roll: f32) -> Isometry3<f32> {
        let rotation = UnitQuaternion::from_axis_angle(&Vector3::y_axis(), yaw.to_radians())
            * UnitQuaternion::from_axis_angle(&Vector3::x_axis(), pitch.to_radians())
            * UnitQuaternion::from_axis_angle(&Vector3::z_axis(), roll.to_radians());
        Isometry3::from_parts(Vector3::from(position).into(), rotation)
    }

    fn head(yaw: f32, pitch: f32, roll: f32) -> Isometry3<f32> {
        pose([0.0, 1.7, 0.0], yaw, pitch, roll)
    }

    #[test]
    fn the_card_is_in_front_of_the_eyes_and_faces_them() {
        let card = placement(&head(0.0, 0.0, 0.0));
        let position = card.translation.vector;
        assert!((position - Vector3::new(0.0, 1.7 - DROP_M, -DISTANCE_M)).norm() < 1e-4);
        assert!((card.rotation * Vector3::z()).z > 0.95);

        let turned = placement(&head(90.0, 0.0, 0.0));
        assert!((turned.translation.vector.x + DISTANCE_M).abs() < 1e-4);
        assert!((turned.rotation * Vector3::z()).x > 0.95);
    }

    #[test]
    fn the_card_is_upright_for_the_head_in_any_position() {
        for (pitch, roll) in [(0.0, 90.0), (0.0, -90.0), (90.0, 0.0), (-10.0, 25.0)] {
            let head = head(30.0, pitch, roll);
            let seen = head.inv_mul(&placement(&head));
            let position = seen.translation.vector;
            assert!((position - Vector3::new(0.0, -DROP_M, -DISTANCE_M)).norm() < 1e-4);
            assert!((seen.rotation * Vector3::x()).x > 0.999);
            assert!((seen.rotation * Vector3::y()).y > 0.98);
        }
    }

    #[test]
    fn aims_at_texture_pixels() {
        let overlay = pose([0.0, 1.5, -1.0], 0.0, 0.0, 0.0);
        let pitch = -POINTER_PITCH.to_degrees();
        let centre = aim(&pose([0.0, 1.5, 0.0], 0.0, pitch, 0.0), &overlay).unwrap();
        assert!((centre.0 - layout::WIDTH / 2.0).abs() < 0.1, "{centre:?}");
        assert!((centre.1 - layout::HEIGHT / 2.0).abs() < 0.1, "{centre:?}");

        let corner = aim(&pose([WIDTH_M / 2.0, 1.55, 0.0], 0.0, pitch, 0.0), &overlay).unwrap();
        assert!((corner.0 - layout::WIDTH).abs() < 0.1, "{corner:?}");
        assert!(corner.1 < layout::HEIGHT / 2.0, "{corner:?}");
    }

    #[test]
    fn a_controller_behind_or_facing_away_does_not_aim() {
        let overlay = pose([0.0, 1.5, -1.0], 0.0, 0.0, 0.0);
        assert!(aim(&pose([0.0, 1.5, 0.0], 180.0, 0.0, 0.0), &overlay).is_none());
        assert!(aim(&pose([0.0, 1.5, -2.0], 0.0, 0.0, 0.0), &overlay).is_none());
    }

    #[test]
    fn matrices_survive_the_round_trip() {
        let original = pose([1.0, 2.0, 3.0], 40.0, 20.0, 10.0);
        let back = isometry(&matrix(&original).0);
        assert!((back.translation.vector - original.translation.vector).norm() < 1e-5);
        assert!(back.rotation.angle_to(&original.rotation) < 1e-3);
    }
}
