package com.example.velora

// Windows virtual-key codes, modifiers first. Each must be allowed by the host's
// desktop_input.rs. Ctrl+Alt+Del is absent: Windows does not allow injecting it.
internal class WindowsShortcut(val label: String, val keys: IntArray)

private const val CTRL = 0xa2
private const val SHIFT = 0xa0
private const val ALT = 0xa4
private const val WIN = 0x5b

internal val WINDOWS_SHORTCUTS = listOf(
    WindowsShortcut("Escape", intArrayOf(0x1b)),
    WindowsShortcut("Enter", intArrayOf(0x0d)),
    WindowsShortcut("Tab", intArrayOf(0x09)),
    WindowsShortcut("Windows / Start", intArrayOf(WIN)),
    WindowsShortcut("Backspace", intArrayOf(0x08)),
    WindowsShortcut("Switch window (Alt+Tab)", intArrayOf(ALT, 0x09)),
    WindowsShortcut("Close window (Alt+F4)", intArrayOf(ALT, 0x73)),
    WindowsShortcut("Show desktop (Win+D)", intArrayOf(WIN, 0x44)),
    WindowsShortcut("Task Manager (Ctrl+Shift+Esc)", intArrayOf(CTRL, SHIFT, 0x1b)),
    WindowsShortcut("Copy (Ctrl+C)", intArrayOf(CTRL, 0x43)),
    WindowsShortcut("Paste (Ctrl+V)", intArrayOf(CTRL, 0x56)),
    WindowsShortcut("Undo (Ctrl+Z)", intArrayOf(CTRL, 0x5a)),
)
