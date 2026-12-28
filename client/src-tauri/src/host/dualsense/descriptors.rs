//! Fixed USB profile of the standard wired controller (054c:0ce6).
//! Interface/endpoint and report layouts: https://github.com/nondebug/dualsense
//! Deliberately built here, never supplied by the remote controller.
use airhand_dock::usb::{DeviceInfo, Speed};

pub const HID: [u8; 9] = [9, 0x21, 0x11, 1, 0, 1, 0x22, 17, 1];

pub fn info() -> DeviceInfo {
    let device = [
        18, 1, 0, 2, 0, 0, 0, 64, 0x4c, 5, 0xe6, 12, 0, 1, 1, 2, 0, 1,
    ];
    let mut config = vec![
        9, 2, 227, 0, 4, 1, 0, 0xc0, 250,
        // Audio control. USB -> feature unit 2 -> speaker; headset -> unit 5 -> USB.
        9, 4, 0, 0, 0, 1, 1, 0, 0, 10, 36, 1, 0, 1, 73, 0, 2, 1, 2, 12, 36, 2, 1, 1, 1, 6, 4, 51, 0,
        0, 0, 12, 36, 6, 2, 1, 1, 3, 0, 0, 0, 0, 0, 9, 36, 3, 3, 1, 3, 4, 2, 0, 12, 36, 2, 4, 2, 4,
        3, 2, 3, 0, 0, 0, 9, 36, 6, 5, 4, 1, 3, 0, 0, 9, 36, 3, 6, 1, 1, 1, 5, 0,
    ];
    for (iface, terminal, channels, endpoint, attr, size) in
        [(1, 1, 4, 1, 9, 392u16), (2, 6, 2, 0x82, 5, 196)]
    {
        let [lo, hi] = size.to_le_bytes();
        config.extend_from_slice(&[
            9, 4, iface, 0, 0, 1, 2, 0, 0, 9, 4, iface, 1, 1, 1, 2, 0, 0, 7, 36, 1, terminal, 1, 1,
            0, 11, 36, 2, 1, channels, 2, 16, 1, 0x80, 0xbb, 0, 9, 5, endpoint, attr, lo, hi, 4, 0,
            0, 7, 37, 1, 0, 0, 0, 0,
        ]);
    }
    config.extend_from_slice(&[9, 4, 3, 0, 2, 3, 0, 0, 0]);
    config.extend_from_slice(&HID);
    config.extend_from_slice(&[7, 5, 0x84, 3, 64, 0, 6, 7, 5, 3, 3, 64, 0, 6]);
    DeviceInfo::new(Speed::High, device, config)
        .expect("static DualSense profile")
        .with_string(1, "Sony Interactive Entertainment")
        .with_string(2, "DualSense Wireless Controller")
}

#[rustfmt::skip]
pub fn report() -> Vec<u8> {
    let mut r = vec![
        5,1,9,5,0xa1,1,0x85,1, // Game Pad, report 1
        9,48,9,49,9,50,9,53,9,51,9,52,21,0,38,255,0,117,8,149,6,129,2,
        6,0,255,9,32,149,1,129,2, // sequence
        5,1,9,57,21,0,37,7,53,0,70,59,1,101,20,117,4,149,1,129,66,101,0,
        5,9,25,1,41,15,21,0,37,1,117,1,149,15,129,2, // buttons
        6,0,255,9,33,149,13,129,2,
        6,0,255,9,34,21,0,38,255,0,117,8,149,52,129,2, // sensors, touch, battery
        133,2,9,35,149,47,145,2, // output
    ];
    for (id, usage, count) in [
        (5,51,40),(8,52,47),(9,36,19),(10,37,26),(32,38,63),(33,39,4),(34,64,63),
        (128,40,63),(129,41,63),(130,42,9),(131,43,63),(132,44,63),(133,45,2),
        (160,46,1),(224,47,63),(240,48,63),(241,49,63),(242,50,15),(244,53,63),(245,54,3),
    ] {
        r.extend_from_slice(&[133,id,9,usage,149,count,177,2]);
    }
    r.push(192);
    r
}
