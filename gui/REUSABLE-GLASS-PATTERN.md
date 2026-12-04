# Reusable Glass Morphism Pattern for Hyprnux Apps

This document describes the standardized glass morphism pattern used across all Hyprnux GUI applications.

## Overview

All Hyprnux GUI applications share a consistent glass morphism design that:
1. **Auto-detects compositor blur support** and adjusts opacity accordingly
2. **Uses a shared naming pattern** (`hyprnux-*`) for unified Hyprland rules
3. **Provides fallback styling** for non-Hyprland environments

## Implementation Pattern

### 1. Binary Naming Convention

**All Hyprnux GUI binaries must use the `hyprnux-` prefix:**

```toml
# Cargo.toml
[package]
name = "hyprnux-droplet-gui"  # ✅ Correct
# name = "droplet-gui"         # ❌ Wrong - won't match Hyprland rules
```

The binary name becomes the window class automatically in Wayland/X11.

### 2. Compositor Detection

Detect Hyprland at startup using the environment variable:

```rust
fn main() -> iced::Result {
    // Detect if running under Hyprland compositor
    let has_hyprland_blur = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok();
    
    app::YourApp::run(Settings {
        window: iced::window::Settings {
            decorations: false,
            transparent: true,
            ..Default::default()
        },
        flags: has_hyprland_blur,  // Pass to app
        ..Default::default()
    })
}
```

### 3. Application State

Store compositor detection in your app state:

```rust
pub struct YourApp {
    // ... other fields
    has_compositor_blur: bool,
}

impl Application for YourApp {
    type Flags = bool;
    
    fn new(has_compositor_blur: Self::Flags) -> (Self, Command<Message>) {
        (
            Self {
                // ... other fields
                has_compositor_blur,
            },
            // ... commands
        )
    }
}
```

### 4. Adaptive Opacity Styling

Adjust opacity based on compositor support:

```rust
fn view(&self) -> Element<'_, Message> {
    let has_blur = self.has_compositor_blur;
    
    container(your_content)
        .style(move |_theme: &Theme| {
            // Low opacity with blur, high opacity without
            let opacity = if has_blur { 0.3 } else { 0.85 };
            
            container::Appearance {
                background: Some(Background::Color(
                    Color::from_rgba(0.1, 0.1, 0.15, opacity)
                )),
                border: Border {
                    color: Color::TRANSPARENT,
                    width: 0.0,
                    radius: 0.0.into(),
                },
                ..Default::default()
            }
        })
}
```

## Hyprland Configuration

### Single Rule for Hyprnux Apps Only

Use regex pattern matching to apply rules to all `hyprnux-*` apps **without affecting other applications**:

```conf
# ~/.config/hypr/hyprland.conf

# Optional: Enable blur globally (affects all windows)
# You can skip this if you only want blur for Hyprnux apps
decoration {
    blur {
        enabled = true
        size = 8
        passes = 3
        new_optimizations = true
    }
}

# Apply ONLY to hyprnux-* applications (not other apps)
windowrulev2 = opacity 0.95 0.85,class:^(hyprnux-.*)$
windowrulev2 = blur,class:^(hyprnux-.*)$
```

**What this does:**
- ✅ Applies glass effect to `hyprnux-*` apps only
- ✅ Your browsers, terminals, editors remain unaffected
- ✅ Single rule covers all current and future Hyprnux apps

This single rule will match:
- `hyprnux-droplet-gui`
- `hyprnux-settings`
- `hyprnux-installer`
- Any future `hyprnux-*` application

**But NOT:**
- Firefox, Chrome, Brave
- Kitty, Alacritty, terminals
- VSCode, other editors
- Any non-hyprnux application

### Verify Window Class

Check the actual window class with:

```bash
hyprctl clients | grep -A 5 hyprnux
```

## Behavior Matrix

| Environment | Compositor Blur | App Opacity | Result |
|-------------|----------------|-------------|---------|
| Hyprland | ✅ Enabled | 0.3 (low) | Beautiful glass effect |
| Hyprland | ❌ Disabled | 0.85 (high) | Readable, semi-transparent |
| Other WM | N/A | 0.85 (high) | Readable, semi-transparent |

## Benefits

### 1. **Single Configuration**
- One Hyprland rule applies to all Hyprnux apps
- No need to update config for each new app

### 2. **Automatic Fallback**
- Apps detect compositor capabilities
- Adjust opacity for readability without blur
- Works on any window manager/compositor

### 3. **Consistent UX**
- All Hyprnux apps have the same look and feel
- Users get familiar glass effect across the suite

### 4. **Future-Proof**
- New apps automatically inherit the pattern
- Just follow naming convention and implementation

## Example Apps

### hyprnux-droplet-gui
Hardware optimization droplet manager with glass effect.

### Future Apps
- `hyprnux-settings` - System settings manager
- `hyprnux-installer` - Installation wizard
- `hyprnux-updater` - Update manager
- `hyprnux-monitor` - System monitor

All will share the same glass morphism styling automatically.

## Testing

### Test with Hyprland
```bash
# Should show low opacity with blur
./target/release/hyprnux-droplet-gui
```

### Test without Hyprland
```bash
# Should show higher opacity for readability
unset HYPRLAND_INSTANCE_SIGNATURE
./target/release/hyprnux-droplet-gui
```

### Verify Detection
Add debug output in `main()`:
```rust
let has_hyprland_blur = std::env::var("HYPRLAND_INSTANCE_SIGNATURE").is_ok();
println!("Compositor blur detected: {}", has_hyprland_blur);
```

## Troubleshooting

### App not matching Hyprland rules
- Check binary name starts with `hyprnux-`
- Verify with: `hyprctl clients | grep class`
- Ensure regex pattern uses `^(hyprnux-.*)$`

### No blur visible
- Check `decoration.blur.enabled = true`
- Verify window rule with: `hyprctl clients`
- Increase blur passes (3-4 recommended)

### Text not readable
- App should auto-detect and use higher opacity
- Check `HYPRLAND_INSTANCE_SIGNATURE` env var
- Manually increase opacity in window rules if needed

## Migration Guide

To convert an existing Hyprnux app to this pattern:

1. **Rename binary** to use `hyprnux-` prefix
2. **Add compositor detection** in `main()`
3. **Update Flags type** to `bool`
4. **Store detection** in app state
5. **Apply adaptive opacity** in view styling
6. **Test both environments** (with/without Hyprland)

No Hyprland config changes needed - existing regex rule covers all apps!
