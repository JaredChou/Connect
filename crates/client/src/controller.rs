use serde::{Deserialize, Serialize};
#[derive(Clone, Copy, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Access {
    pub sound: bool,
    pub keyboard: bool,
    pub mouse: bool,
    pub pads: bool,
}
impl Default for Access {
    fn default() -> Self {
        Self {
            sound: true,
            keyboard: false,
            mouse: false,
            pads: false,
        }
    }
}
impl Access {
    pub fn toggle(&mut self, i: usize) {
        let field = match i {
            0 => &mut self.sound,
            1 => &mut self.keyboard,
            2 => &mut self.mouse,
            3 => &mut self.pads,
            _ => return,
        };
        *field = !*field;
    }
    pub fn list(self) -> [bool; 4] {
        [self.sound, self.keyboard, self.mouse, self.pads]
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Pad {
    pub buttons: u16,
    pub triggers: [u8; 2],
    pub axes: [i16; 4],
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rumble {
    pub index: u8,
    pub large: u8,
    pub small: u8,
}

#[derive(Default, Clone)]
pub struct PadState {
    pub name: String,
    pub axes: [i16; 4],
    pub down: u16,
    pub rumble: bool,
    pub instance: u32,
}
