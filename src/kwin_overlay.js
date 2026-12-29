// KWin paints active fullscreen windows above its ordinary keep-above layer.
// Elevate only the chat's painting, leaving the active application's input alone.
function watch(window) {
    if (window.pid !== targetPid || !window.normalWindow)
        return;

    effects.windowAdded.disconnect(watch);
    let locked = false;
    function update() {
        effects.setElevatedWindow(window, !locked && window.keepAbove && !window.minimized);
    }
    function lockChanged(value) {
        locked = value;
        update();
    }
    function closed(closing) {
        if (closing !== window)
            return;
        effects.setElevatedWindow(window, false);
        effects.screenLockingChanged.disconnect(lockChanged);
        effects.windowClosed.disconnect(closed);
        // The input script unloads this effect; effects can't make D-Bus calls.
    }
    effects.windowClosed.connect(closed);
    effects.screenLockingChanged.connect(lockChanged);
    window.windowKeepAboveChanged.connect(update);
    window.minimizedChanged.connect(update);
    update();
}

effects.windowAdded.connect(watch);
effects.stackingOrder.forEach(watch);
