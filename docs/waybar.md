# Waybar Integration (Linux only)

`rasklad waybar` streams newline-delimited JSON status updates designed specifically for Waybar's `custom/*` module.

## Privacy Invariant

By default, `rasklad waybar` **never** prints typed or corrected words. It only emits:
- `text`: current layout and state (`EN`, `RU`, `EN ⏸`, `RU ⏸`, `EN !`, `RU !`, or `OFF`)
- `tooltip`:
  - `active-en` / `active-ru`: backend name, input mode, active state, and integer correction counter
  - `paused`: backend name, paused state, and integer correction counter (no input mode)
  - `degraded`: backend name, input mode, and degraded reason (no correction counter)
  - `stopped`: `"rasklad agent is not running"`
- `class` / `alt`: one of `active-en`, `active-ru`, `paused`, `degraded`, `stopped`

## `~/.config/waybar/config.jsonc`

```jsonc
"custom/rasklad": {
  "exec": "rasklad waybar",
  "return-type": "json",
  "on-click": "rasklad toggle",
  "on-click-right": "rasklad convert-selection"
}
```

Add `"custom/rasklad"` to `"modules-right"` (or wherever you prefer).

## `~/.config/waybar/style.css`

```css
#custom-rasklad {
  padding: 0 8px;
  font-weight: 600;
}

#custom-rasklad.active-en {
  color: #a6e3a1;
}

#custom-rasklad.active-ru {
  color: #89b4fa;
}

#custom-rasklad.paused {
  color: #f9e2af;
}

#custom-rasklad.degraded {
  color: #fab387;
}

#custom-rasklad.stopped {
  color: #f38ba8;
}
```
