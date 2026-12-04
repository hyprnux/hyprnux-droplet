# Hyprland Glass Effect Limitations & Workarounds

## Known Issues and Solutions

### 1. Gray Border Around Window

**Problem:** Hyprland's global `border_size` setting adds borders to all windows.

**Solution:** Add `noborder` rule for Hyprnux apps:
```conf
windowrulev2 = noborder,title:^(Hyprnux .*)$
```

### 2. Global `no_blur` Rule Conflict

**Problem:** If you have a global rule like `windowrule = match:class .*, no_blur on`, it disables blur for all windows.

**Solution:** Use `windowrulev2` with title matching (higher priority):
```conf
# This overrides the global no_blur rule
windowrulev2 = blur,title:^(Hyprnux .*)$
```

**Important:** The `windowrulev2` rules must be loaded AFTER the global `no_blur` rule in your config file order.

### 3. Per-Window Blur Settings Not Supported

**Problem:** Hyprland's blur parameters (`size`, `passes`) are GLOBAL. You cannot have different blur intensity for different windows.

**Current Limitation:** 
- `decoration.blur.size` applies to ALL windows with blur enabled
- `decoration.blur.passes` applies to ALL windows with blur enabled

**Workarounds:**

**Option A: Accept Global Blur**
Set blur parameters that work reasonably for both Hyprnux apps and other apps:
```conf
decoration {
    blur {
        enabled = true
        size = 6        # Compromise between light and heavy
        passes = 2
    }
}
```

**Option B: Toggle Blur Dynamically**
Use the provided script to switch between modes:
```bash
# Heavy blur for Hyprnux apps
./gui/toggle-blur-mode.sh heavy

# Light blur for normal work
./gui/toggle-blur-mode.sh light
```

**Option C: Disable Global Blur, Enable Per-Window**
```conf
decoration {
    blur {
        enabled = true   # Must be true for windowrulev2 blur to work
        size = 12        # Will apply when blur is enabled
        passes = 4
    }
}

# Disable blur for everything by default
windowrule = match:class .*, no_blur on

# Enable only for Hyprnux apps
windowrulev2 = blur,title:^(Hyprnux .*)$
```

This way only Hyprnux apps get the heavy blur, but you need to manage the global no_blur rule carefully.

### 4. Floating Window Blur Shows Wallpaper

**Problem:** When a Hyprnux app is floating, the blur effect shows the wallpaper behind it, not the windows behind it.

**Why:** Hyprland's blur works on compositor layers:
- Wallpaper layer (bottom)
- Tiled windows layer
- Floating windows layer (top)

Floating windows blur the layer below them (wallpaper), not other windows.

**Solution:** **Keep Hyprnux apps tiled** (not floating) for the best glass effect.

If you must use floating:
```conf
# Accept that blur will show wallpaper
windowrulev2 = float,title:^(Hyprnux .*)$
windowrulev2 = center,title:^(Hyprnux .*)$
```

**Alternative:** Use a solid color wallpaper or gradient so the blur effect is still visible.

### 5. Window Class Empty Unless the App Sets an app_id

**Problem:** Iced leaves the Wayland `app_id` empty unless the application sets one, so the window class is empty. Droplet GUI sets `hyprnux-droplet`, the name of its launcher entry; the window rules still match by title.

**Solution:** Match by title instead of class:
```conf
# ❌ Not reliable - a window that sets no app_id has an empty class
windowrulev2 = blur,class:^(hyprnux-.*)$

# ✅ Works - match by title
windowrulev2 = blur,title:^(Hyprnux .*)$
```

**Keep in mind:** The title stays the key for the rules, so a window needs no app_id to get the glass effect.

## Recommended Configuration

For the best experience with Hyprnux glass effect:

```conf
# ~/.config/hypr/hyprland.conf or custom/rules.conf

# Global blur settings (compromise for all apps)
decoration {
    blur {
        enabled = true
        size = 8
        passes = 3
        new_optimizations = true
    }
}

# Optional: Disable blur globally, enable per-app
# windowrule = match:class .*, no_blur on

# Hyprnux apps glass effect (MUST come after global no_blur if used)
windowrulev2 = noborder,title:^(Hyprnux .*)$
windowrulev2 = opacity 0.95 0.85,title:^(Hyprnux .*)$
windowrulev2 = blur,title:^(Hyprnux .*)$

# Keep them tiled (not floating) for best blur effect
# windowrulev2 = tile,title:^(Hyprnux .*)$  # Optional: force tiled
```

## Testing Your Configuration

1. **Check if rules are applied:**
```bash
hyprctl clients | grep -A 20 "Hyprnux"
```

2. **Check blur settings:**
```bash
hyprctl getoption decoration:blur:enabled
hyprctl getoption decoration:blur:size
hyprctl getoption decoration:blur:passes
```

3. **Test rule priority:**
```bash
# Launch app
./target/release/hyprnux-droplet-gui

# Check active rules
hyprctl clients | grep -B 2 -A 15 "Hyprnux Droplet"
```

4. **Toggle blur dynamically:**
```bash
# Heavy blur
./gui/toggle-blur-mode.sh heavy

# Light blur  
./gui/toggle-blur-mode.sh light
```

## Summary

| Issue | Solution | Limitation |
|-------|----------|------------|
| Gray border | `noborder` rule | None |
| no_blur conflict | `windowrulev2` after global rule | Must maintain config order |
| Per-window blur | Not supported | Use toggle script or accept global |
| Floating blur | Keep tiled | Hyprland architecture limitation |
| Empty class on a window that sets no app_id | Match by title | The title stays the key for the rules |

The glass effect works best when:
- ✅ Apps are **tiled** (not floating)
- ✅ Rules come **after** global no_blur
- ✅ Blur is **enabled globally**
- ✅ Border is **disabled** for Hyprnux apps
