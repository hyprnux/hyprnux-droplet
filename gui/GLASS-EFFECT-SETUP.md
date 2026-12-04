# Glass Morphism Effect Setup

The hyprnux-droplet GUI uses a glass morphism design with transparency and blur effects.

## Requirements

The blur effect requires **Hyprland compositor** configuration. The application provides the transparency, but Hyprland applies the blur.

## Setup Instructions

### 1. Enable Blur in Hyprland (Optional)

If you want blur globally for all windows, add this to `~/.config/hypr/hyprland.conf`:

```conf
decoration {
    blur {
        enabled = true
        size = 8
        passes = 3
        new_optimizations = true
    }
}
```

**Note:** The Hyprnux apps will work with or without global blur enabled. The window rules below apply blur specifically to Hyprnux apps only.

### 2. Add Hyprnux-Specific Window Rules

These rules apply **ONLY to hyprnux-* apps**, not your other applications:

```conf
# Glass effect for ALL hyprnux-* apps (not other apps)
windowrulev2 = opacity 0.95 0.85,class:^(hyprnux-.*)$
windowrulev2 = blur,class:^(hyprnux-.*)$
```

Or source the provided config file:

```conf
source = /path/to/hyprnux-droplet/gui/hyprland-blur.conf
```

**This means:**
- ✅ Hyprnux apps get glass effect with blur
- ✅ Your other apps (browsers, terminals, etc.) are unaffected
- ✅ You control blur separately for Hyprnux vs everything else

### 3. Reload Hyprland

After adding the configuration:

```bash
hyprctl reload
```

Or restart Hyprland.

### 4. Launch the GUI

```bash
./target/release/hyprnux-droplet-gui
```

## Visual Effect

With proper configuration, you should see:
- ✅ **Transparent background** showing your desktop through the window
- ✅ **Blurred backdrop** creating the frosted glass effect
- ✅ **No borders** - clean borderless window
- ✅ **Readable text** with subtle tinted background

## Troubleshooting

### No blur visible
- Check that `blur.enabled = true` in Hyprland config
- Verify window class with: `hyprctl clients | grep hyprnux`
- Ensure blur passes is at least 2-3

### Window has borders
- The GUI is borderless (`decorations: false`)
- If you see borders, they're from Hyprland window rules
- Check for conflicting `windowrulev2` rules

### Text not readable
- Adjust opacity values in window rules
- First value (0.95) is active opacity
- Second value (0.85) is inactive opacity
- Increase for more readability

## Advanced Customization

### More aggressive blur
```conf
decoration {
    blur {
        size = 12
        passes = 4
    }
}
```

### Floating window
```conf
windowrulev2 = float,class:(hyprnux-droplet-gui)
windowrulev2 = center,class:(hyprnux-droplet-gui)
windowrulev2 = size 1200 800,class:(hyprnux-droplet-gui)
```

### Shadow effect
```conf
windowrulev2 = shadow,class:(hyprnux-droplet-gui)
```
