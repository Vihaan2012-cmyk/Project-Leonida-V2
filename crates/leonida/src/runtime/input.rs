//! `input.toml` as the keyboard-and-mouse gamepad the game's input shim offers.

use config::Input;
use shims::gameinput::InputConfig;
use shims::gameinput::set_config;

/// The input shim's settings from `input.toml`, and what could not be carried out.
pub fn input_config(input: &Input) -> (InputConfig, Vec<String>) {
    InputConfig::from_input(input)
}

/// Gives the input shim the settings. The window that feeds `submit_input` is the presentation side's.
pub fn configure(config: &InputConfig) {
    set_config(config.clone());
    if let Some(holds) = std::env::var("LEONIDA_HOLD_ACCEPT")
        .ok()
        .and_then(|v| parse_holds(&v))
    {
        hold_accept(holds);
    }
    if let Some(script) = std::env::var("LEONIDA_INPUT_LOOP")
        .ok()
        .and_then(|v| parse_loop(&v))
    {
        input_loop(script);
    }
}

/// A key the test loop presses, and how long it is held.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Press {
    pub virtual_key: u8,
    pub scan_code: u8,
    pub seconds: f64,
}

/// `LEONIDA_INPUT_LOOP`'s parts: when it starts, how often the sequence repeats, and the sequence.
#[derive(Debug, Clone, PartialEq)]
pub struct InputLoop {
    pub first: u64,
    pub every: u64,
    pub presses: Vec<Press>,
}

/// The keys a loop may name, as the window would report them: `(virtual key, scan code)`.
fn named_key(name: &str) -> Option<(u8, u8)> {
    Some(match name {
        "enter" | "a" => (0x0D, 0x1C),
        "esc" | "escape" | "b" => (0x1B, 0x01),
        "space" => (0x20, 0x39),
        "up" => (0x26, 0x48),
        "down" => (0x28, 0x50),
        "left" => (0x25, 0x4B),
        "right" => (0x27, 0x4D),
        "tab" => (0x09, 0x0F),
        _ => return None,
    })
}

/// Reads `<first>/<every>/<key>[*seconds],<key>...`, as in `20/8/down,down,enter*3`. A key held for no stated
/// time is tapped for 0.15 s; keys follow each other 0.25 s apart.
pub fn parse_loop(text: &str) -> Option<InputLoop> {
    let mut parts = text.splitn(3, '/');
    let first = parts.next()?.trim().parse().ok()?;
    let every = parts.next()?.trim().parse().ok()?;
    let presses = parts
        .next()?
        .split(',')
        .map(|step| {
            let (name, seconds) = match step.trim().split_once('*') {
                Some((name, seconds)) => (name, seconds.trim().parse().ok()?),
                None => (step.trim(), 0.15),
            };
            let (virtual_key, scan_code) = named_key(&name.trim().to_ascii_lowercase())?;
            Some(Press {
                virtual_key,
                scan_code,
                seconds,
            })
        })
        .collect::<Option<Vec<_>>>()?;
    let busy: f64 = presses.iter().map(|p| p.seconds + 0.25).sum();
    (!presses.is_empty() && (every as f64) > busy).then_some(InputLoop {
        first,
        every,
        presses,
    })
}

/// `LEONIDA_INPUT_LOOP=<first>/<every>/<keys>`: for tests left running, plays the key sequence every `every`
/// seconds from `first` seconds after start, so a boot can walk through menus (`down,down,enter` picks the third
/// entry of a list).
fn input_loop(script: InputLoop) {
    use shims::gameinput::RawInput;
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(script.first));
        loop {
            let started = std::time::Instant::now();
            shims::trace::note(format!(
                "LEONIDA_INPUT_LOOP: playing {} key(s)",
                script.presses.len()
            ));
            for press in &script.presses {
                let key = |down| RawInput::Key {
                    virtual_key: press.virtual_key,
                    scan_code: u32::from(press.scan_code),
                    down,
                };
                shims::gameinput::submit_input(RawInput::Focus(true));
                shims::gameinput::submit_input(key(true));
                std::thread::sleep(std::time::Duration::from_secs_f64(press.seconds));
                shims::gameinput::submit_input(key(false));
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            let every = std::time::Duration::from_secs(script.every);
            std::thread::sleep(every.saturating_sub(started.elapsed()));
        }
    });
}

/// When test holds of the accept button start, how often they repeat and how long each lasts, in seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holds {
    pub first: u64,
    pub every: u64,
    pub hold: u64,
}

/// Reads `<first>/<every>/<hold>` seconds, as in `120/15/3`.
pub fn parse_holds(text: &str) -> Option<Holds> {
    let mut parts = text.split('/').map(|p| p.trim().parse::<u64>().ok());
    let holds = Holds {
        first: parts.next()??,
        every: parts.next()??,
        hold: parts.next()??,
    };
    (parts.next().is_none() && holds.every > holds.hold && holds.hold > 0).then_some(holds)
}

/// `LEONIDA_HOLD_ACCEPT=<first>/<every>/<hold>`: for tests left running, holds Enter (the accept button of the
/// keyboard gamepad) for `hold` seconds every `every` seconds from `first` seconds after start, as a player would
/// at a "hold to continue" screen.
fn hold_accept(holds: Holds) {
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_secs(holds.first));
        loop {
            shims::trace::note("LEONIDA_HOLD_ACCEPT: holding Enter".to_string());
            for event in accept_events(true) {
                shims::gameinput::submit_input(event);
            }
            std::thread::sleep(std::time::Duration::from_secs(holds.hold));
            for event in accept_events(false) {
                shims::gameinput::submit_input(event);
            }
            std::thread::sleep(std::time::Duration::from_secs(holds.every - holds.hold));
        }
    });
}

/// What the window forwards for Enter going down (after the window gained focus) or up.
fn accept_events(down: bool) -> Vec<shims::gameinput::RawInput> {
    use shims::gameinput::RawInput;
    const RETURN: u8 = 0x0D;
    let key = RawInput::Key {
        virtual_key: RETURN,
        scan_code: 0x1C,
        down,
    };
    if down {
        vec![RawInput::Focus(true), key]
    } else {
        vec![key]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use config::Section;
    use shims::gameinput::abi::buttons;
    use shims::gameinput::config::{Control, Direction, MouseButton, Source, WheelDir, vk};

    fn has(config: &InputConfig, source: Source, control: Control) -> bool {
        config
            .bindings
            .iter()
            .any(|binding| binding.source == source && binding.control == control)
    }

    #[test]
    fn an_input_loop_reads_its_start_period_and_keys() {
        let script = parse_loop("20/8/down,down,enter*3").unwrap();
        assert_eq!((script.first, script.every), (20, 8));
        assert_eq!(script.presses.len(), 3);
        assert_eq!(script.presses[0].virtual_key, 0x28);
        assert_eq!(script.presses[2].virtual_key, 0x0D);
        assert!((script.presses[2].seconds - 3.0).abs() < 1e-9);
        assert_eq!(
            parse_loop("20/2/enter*3"),
            None,
            "the keys outlast the period"
        );
        assert_eq!(parse_loop("20/8/jump"), None, "unknown key");
    }

    #[test]
    fn test_holds_read_first_every_and_hold() {
        assert_eq!(
            parse_holds("120/15/3"),
            Some(Holds {
                first: 120,
                every: 15,
                hold: 3
            })
        );
        assert_eq!(parse_holds("120/3/3"), None);
        assert_eq!(parse_holds("120/15"), None);
        assert_eq!(parse_holds("a/15/3"), None);
    }

    #[test]
    fn the_default_settings_bind_every_action() {
        let (config, skipped) = input_config(&Input::default());
        assert!(skipped.is_empty(), "{skipped:?}");
        assert!(has(
            &config,
            Source::Key(vk::W),
            Control::LeftStick(Direction::Up)
        ));
        assert!(has(
            &config,
            Source::Key(vk::SPACE),
            Control::Button(buttons::A)
        ));
        assert!(has(
            &config,
            Source::Mouse(MouseButton::Left),
            Control::RightTrigger
        ));
        assert!(has(
            &config,
            Source::Mouse(MouseButton::Right),
            Control::LeftTrigger
        ));
        assert!(has(
            &config,
            Source::Key(0x1B),
            Control::Button(buttons::MENU)
        ));
        assert_eq!(config.mouse_sensitivity, 1.0);
    }

    #[test]
    fn menu_keys_the_file_does_not_use_keep_the_shims_bindings() {
        let (config, _) = input_config(&Input::default());
        assert!(has(
            &config,
            Source::Key(vk::RETURN),
            Control::Button(buttons::A)
        ));
        assert!(has(
            &config,
            Source::Key(vk::BACK),
            Control::Button(buttons::B)
        ));
        assert!(has(
            &config,
            Source::Key(vk::DOWN),
            Control::Button(buttons::DPAD_DOWN)
        ));
    }

    #[test]
    fn a_key_the_file_binds_is_not_bound_twice() {
        let input = Input::parse(
            "[keyboard]
jump = [\"Enter\"]
reload = [\"X\"]
",
        )
        .unwrap();
        let (config, _) = input_config(&input);
        assert!(has(
            &config,
            Source::Key(vk::RETURN),
            Control::Button(buttons::A)
        ));
        assert!(has(
            &config,
            Source::Key(vk::X),
            Control::Button(buttons::X)
        ));
        let on_enter = config
            .bindings
            .iter()
            .filter(|binding| binding.source == Source::Key(vk::RETURN))
            .count();
        assert_eq!(on_enter, 1);
        let on_x = config
            .bindings
            .iter()
            .filter(|binding| binding.source == Source::Key(vk::X))
            .count();
        assert_eq!(on_x, 1);
    }

    #[test]
    fn mouse_look_settings_are_carried_out() {
        let input = Input::parse(
            "mouse_invert_y = true
mouse_sensitivity = 2.5
mouse_sensitivity_x = 1.5
mouse_smoothing = 0.4
",
        )
        .unwrap();
        let (config, skipped) = input_config(&input);
        assert_eq!(config.mouse_sensitivity, 2.5);
        assert_eq!(config.look.invert, [false, true]);
        assert_eq!(config.look.sensitivity[0], 1.5);
        assert!((config.look.smoothing - 0.4).abs() < 1e-6);
        let text = skipped.join(
            "
",
        );
        assert!(!text.contains("mouse"), "{text}");
    }

    #[test]
    fn only_gamepad_settings_are_listed_as_not_carried_out() {
        let input = Input::parse(
            "[keyboard]
fire = [\"WheelUp\"]
phone = [\"F5\"]
[dead_zones]
left_stick = 0.3
",
        )
        .unwrap();
        let (config, skipped) = input_config(&input);
        assert!(has(
            &config,
            Source::Key(0x74),
            Control::Button(buttons::DPAD_UP)
        ));
        assert!(has(
            &config,
            Source::Wheel(WheelDir::Up),
            Control::RightTrigger
        ));
        let text = skipped.join(
            "
",
        );
        assert!(!text.contains("WheelUp"), "{text}");
        assert!(text.contains("dead zones"), "{text}");
    }

    #[test]
    fn a_wheel_binding_reaches_the_shim() {
        let input = Input::parse(
            "[mouse_wheel]
up = \"jump\"
",
        )
        .unwrap();
        let (config, _) = input_config(&input);
        assert!(has(
            &config,
            Source::Wheel(WheelDir::Up),
            Control::Button(buttons::A)
        ));
    }

    #[test]
    fn every_key_name_input_toml_accepts_is_known_to_the_shim() {
        for name in config::input::KEYBOARD_KEYS {
            let known = shims::gameinput::settings::virtual_key(name).is_some()
                || name.starts_with("Mouse")
                || name.starts_with("Wheel");
            assert!(known, "{name}");
        }
    }

    #[test]
    fn the_test_hold_reaches_the_title_as_a_held_a_on_the_pad_it_enumerates() {
        use shims::gameinput::abi::kind;
        use shims::gameinput::{Hub, InputConfig};
        let hub = Hub::new(InputConfig::default());
        let held = |hub: &Hub| {
            hub.current_reading(kind::GAMEPAD, None)
                .unwrap()
                .pad
                .buttons
        };
        assert_eq!(held(&hub), 0);
        for event in accept_events(true) {
            hub.input(event);
        }
        assert_eq!(held(&hub), buttons::A);
        for event in accept_events(false) {
            hub.input(event);
        }
        assert_eq!(held(&hub), 0);
    }

    #[test]
    fn a_released_hold_is_a_buttons_change_the_title_uses_to_assign_the_pad() {
        use shims::gameinput::abi::kind;
        use shims::gameinput::{Hub, InputConfig};
        let hub = Hub::new(InputConfig::default());
        let device = Some(shims::gameinput::hub::VIRTUAL_PAD);
        for event in accept_events(true) {
            hub.input(event);
        }
        for event in accept_events(false) {
            hub.input(event);
        }
        let current = hub.current_reading(kind::GAMEPAD, device).unwrap();
        let previous = hub
            .previous_reading(&current, kind::GAMEPAD, device)
            .unwrap();
        assert_eq!(current.pad.buttons, 0);
        assert_eq!(previous.pad.buttons, buttons::A);
        assert!(current.timestamp > previous.timestamp);
    }
}
