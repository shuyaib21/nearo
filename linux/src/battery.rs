//! This computer's battery, from the kernel.

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Battery {
    pub charge: i64,
    pub charging: bool,
    pub count: i64,
}

pub fn read() -> Option<Battery> {
    let (mut total, mut count, mut discharging) = (0, 0, false);
    for entry in std::fs::read_dir("/sys/class/power_supply").ok()?.flatten() {
        let read = |name: &str| std::fs::read_to_string(entry.path().join(name)).unwrap_or_default().trim().to_string();
        // Mice and headsets report a battery too, with scope "Device".
        if read("type") != "Battery" || read("scope") == "Device" {
            continue;
        }
        let Ok(capacity) = read("capacity").parse::<i64>() else { continue };
        total += capacity.clamp(0, 100);
        count += 1;
        discharging |= read("status") == "Discharging";
    }
    (count > 0).then(|| Battery { charge: total / count, charging: !discharging, count })
}
