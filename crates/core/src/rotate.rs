//! Turning the device's orientation by 90 degrees without moving it: CoreDevice's
//! `com.apple.coredevice.devicecontrol` service, as if the person turned the device (PITFALLS #82).

use anyhow::{Result, bail};
use idevice::{
    ReadWrite,
    core_device::{Orientation, OrientationServiceClient, RotationDirection},
};
use serde::Serialize;

use crate::{Session, step};

/// Which way to turn: `left` is counter-clockwise, `right` clockwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Turn {
    Left,
    Right,
}

impl Turn {
    pub fn parse(s: &str) -> Result<Self> {
        match s {
            "left" => Ok(Turn::Left),
            "right" => Ok(Turn::Right),
            other => bail!("unknown direction `{other}`: left, right or restore"),
        }
    }

    /// Quarter turns clockwise.
    pub fn quarters(self) -> i32 {
        match self {
            Turn::Left => -1,
            Turn::Right => 1,
        }
    }
}

/// The device's orientation as `devicecontrol` reported it after a turn.
#[derive(Debug, Clone, Serialize)]
pub struct Rotated {
    /// The device's orientation: `portrait`, `portrait_upside_down`, `landscape_left`,
    /// `landscape_right`, `face_up` or `face_down` (or the device's own word for another).
    pub device_orientation: String,
    /// The last orientation that wasn't face up or down.
    pub non_flat_orientation: String,
    /// Rotation lock is on. The device turned anyway in pymobiledevice3's tests (PITFALLS #82).
    pub rotation_locked: bool,
}

fn orientation_name(o: &Orientation) -> String {
    match o {
        Orientation::Portrait => "portrait".into(),
        Orientation::PortraitUpsideDown => "portrait_upside_down".into(),
        Orientation::LandscapeLeft => "landscape_left".into(),
        Orientation::LandscapeRight => "landscape_right".into(),
        Orientation::FaceUp => "face_up".into(),
        Orientation::FaceDown => "face_down".into(),
        Orientation::Unknown(s) => s.clone(),
    }
}

/// The turns that undo `quarters` quarter turns clockwise, the fewest of them.
pub fn undo(quarters: i32) -> Vec<Turn> {
    match quarters.rem_euclid(4) {
        0 => Vec::new(),
        1 => vec![Turn::Left],
        2 => vec![Turn::Right, Turn::Right],
        _ => vec![Turn::Right],
    }
}

impl Session {
    /// Turns the device a quarter turn. Whether the screen follows is up to the app in front (the
    /// home screen of most iPhones stays portrait): read the display afterwards.
    pub async fn rotate(&mut self, turn: Turn) -> Result<Rotated> {
        let mut client: OrientationServiceClient<Box<dyn ReadWrite>> = self.connect().await?;
        let direction = match turn {
            Turn::Left => RotationDirection::Left,
            Turn::Right => RotationDirection::Right,
        };
        let state = step("rotation request", client.rotate(direction)).await?;
        Ok(Rotated {
            device_orientation: orientation_name(&state.orientation),
            non_flat_orientation: orientation_name(&state.non_flat_orientation),
            rotation_locked: state.locked,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn undoes_turns_with_the_fewest() {
        assert!(undo(0).is_empty());
        assert!(undo(4).is_empty());
        assert_eq!(undo(1), vec![Turn::Left]);
        assert_eq!(undo(-1), vec![Turn::Right]);
        assert_eq!(undo(3), vec![Turn::Right]);
        assert_eq!(undo(-2).len(), 2);
    }
}
