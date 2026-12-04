#!/bin/bash
# Toggle between light blur (for most apps) and heavy blur (for Hyprnux apps)

MODE="${1:-heavy}"

if [ "$MODE" = "heavy" ]; then
    # Heavy blur for glass effect
    hyprctl keyword decoration:blur:size 12
    hyprctl keyword decoration:blur:passes 4
    echo "✓ Heavy blur enabled (size=12, passes=4)"
else
    # Light blur for normal apps
    hyprctl keyword decoration:blur:size 3
    hyprctl keyword decoration:blur:passes 1
    echo "✓ Light blur enabled (size=3, passes=1)"
fi
