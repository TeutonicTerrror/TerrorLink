import QtQuick
import QtQuick.Window as Quick
import org.kde.kwin

// KWin's paint elevation doesn't change pointer hit testing. Match only the
// visible chat rectangle while a different fullscreen window owns focus.
Quick.Window {
    id: overlay
    property var chat: null
    readonly property var game: Workspace.activeWindow
    // Must not be Qt.Tool or Qt.Popup. KWin gives those a popup grab, which
    // swallows every press on the application and closes this window.
    flags: Qt.FramelessWindowHint | Qt.WindowDoesNotAcceptFocus | Qt.ToolTip
    color: "transparent"
    // KWin can still be destroying its internal window during windowRemoved.
    // Never bind geometry to a disappearing object or reset it on removal.
    // Reconcile once the current focus/geometry transition has completed.
    function syncWindow() {
        const w = chat
        holdFullscreen()
        if (!w || !game || game === w || !game.fullScreen ||
                !w.keepAbove || w.minimized || w.hidden ||
                (!w.onAllDesktops && w.desktops.indexOf(Workspace.currentDesktop) < 0) ||
                (w.activities.length && w.activities.indexOf(Workspace.currentActivity) < 0) ||
                w.x >= game.x + game.width || w.x + w.width <= game.x ||
                w.y >= game.y + game.height || w.y + w.height <= game.y) {
            visible = false
            return
        }
        x = Math.round(w.x)
        y = Math.round(w.y)
        width = Math.round(w.width)
        height = Math.round(w.height)
        visible = true
    }

    function scheduleSync() {
        Qt.callLater(overlay.syncWindow)
    }

    // A fullscreen window drops below the desktop panel once the chat takes
    // focus. Keep it above the panel until the focus moves elsewhere.
    property var held: null
    property var recent: null
    function besideChat(c) {
        return c && !c.minimized && !c.hidden && c.output === chat.output &&
               (c.onAllDesktops || c.desktops.indexOf(Workspace.currentDesktop) >= 0) &&
               (!c.activities.length || c.activities.indexOf(Workspace.currentActivity) >= 0)
    }
    function coveredFullscreen() {
        const w = chat
        if (game && game !== w) recent = game.fullScreen ? game : null
        if (!w || game !== w || !w.keepAbove || w.minimized || w.hidden) return null
        if (besideChat(recent) && recent.fullScreen) return recent
        // The chat may have started or been focused before anything else.
        const stack = Workspace.stackingOrder
        for (let i = stack.length - 1; i >= 0; --i) {
            const c = stack[i]
            // KWin's own windows, including this one, have no resource class.
            if (!c || c === w || !c.resourceClass || !besideChat(c) ||
                    !(c.normalWindow || c.fullScreen) || (c.keepAbove && c !== held))
                continue
            return c.fullScreen ? c : null
        }
        return null
    }
    function holdFullscreen() {
        const next = coveredFullscreen()
        if (next === held) return
        const previous = held
        held = next
        if (previous) previous.keepAbove = false
        if (next) {
            next.keepAbove = true
            Workspace.raiseWindow(next)
            Workspace.raiseWindow(chat)
        }
    }

    onChatChanged: scheduleSync()
    onGameChanged: scheduleSync()
    Connections {
        target: overlay.chat
        function onFrameGeometryChanged() { overlay.scheduleSync() }
        function onKeepAboveChanged() { overlay.scheduleSync() }
        function onMinimizedChanged() { overlay.scheduleSync() }
        function onHiddenChanged() { overlay.scheduleSync() }
        function onDesktopsChanged() { overlay.scheduleSync() }
        function onActivitiesChanged() { overlay.scheduleSync() }
    }
    Connections {
        target: overlay.game
        function onFullScreenChanged() { overlay.scheduleSync() }
        function onFrameGeometryChanged() { overlay.scheduleSync() }
    }

    Connections {
        target: overlay.held
        function onFullScreenChanged() { overlay.scheduleSync() }
        function onMinimizedChanged() { overlay.scheduleSync() }
        function onOutputChanged() { overlay.scheduleSync() }
    }

    function watch(w) {
        if (w.pid === TARGET_PID && w.normalWindow)
            chat = w
    }
    Component.onCompleted: {
        for (let i = 0; i < Workspace.windows.length; ++i)
            watch(Workspace.windows[i])
    }
    Connections {
        target: Workspace
        function onCurrentDesktopChanged() { overlay.scheduleSync() }
        function onCurrentActivityChanged() { overlay.scheduleSync() }
        function onWindowActivated() { overlay.scheduleSync() }
        function onWindowAdded(w) { overlay.watch(w) }
        function onWindowRemoved(w) {
            if (w === overlay.held) overlay.held = null
            if (w === overlay.recent) overlay.recent = null
            if (w === overlay.chat) {
                overlay.chat = null
                overlay.holdFullscreen()
                Qt.callLater(function() { unloadEffect.call(); cleanup.call() })
            }
        }
    }
    DBusCall {
        id: unloadEffect
        service: "org.kde.KWin"
        path: "/Effects"
        dbusInterface: "org.kde.kwin.Effects"
        method: "unloadEffect"
        arguments: ["SCRIPT_NAME"]
    }
    DBusCall {
        id: cleanup
        service: "org.kde.KWin"
        path: "/Scripting"
        dbusInterface: "org.kde.kwin.Scripting"
        method: "unloadScript"
        arguments: ["SCRIPT_NAME"]
    }
    DBusCall {
        id: pointer
        service: "BUS_NAME"
        path: "/TerrorLink"
        dbusInterface: "org.terrorlink.Overlay"
        method: "Pointer"
        onFinished: result => area.confirmDrag(result[0], area.pressedButtons)
        // A transient pointer RPC failure should never unload this window.
        onFailed: area.stopDrag()
    }
    MouseArea {
        id: area
        property int serial: 0
        property bool dragging: false
        property point grabOffset
        property point latest
        property int resizeEdges: 0
        property rect initialFrame
        property point initialPointer
        readonly property int hoverEdges: overlay.chat && !overlay.chat.maximizeMode ? edgesAt(mouseX, mouseY, width, height) : 0
        cursorShape: resizeCursor(resizeEdges || (dragging ? 0 : hoverEdges))

        // Match the six logical pixel handles in app.rs. The overlay owns the
        // press, so the Wayland client cannot initiate a native resize.
        function edgesAt(x, y, w, h) {
            return (x < 6 ? Qt.LeftEdge : x >= w - 6 ? Qt.RightEdge : 0) |
                   (y < 6 ? Qt.TopEdge : y >= h - 6 ? Qt.BottomEdge : 0)
        }
        function resizeCursor(edges) {
            if (edges === (Qt.LeftEdge | Qt.TopEdge) || edges === (Qt.RightEdge | Qt.BottomEdge))
                return Qt.SizeFDiagCursor
            if (edges === (Qt.RightEdge | Qt.TopEdge) || edges === (Qt.LeftEdge | Qt.BottomEdge))
                return Qt.SizeBDiagCursor
            if (edges & (Qt.LeftEdge | Qt.RightEdge)) return Qt.SizeHorCursor
            if (edges & (Qt.TopEdge | Qt.BottomEdge)) return Qt.SizeVerCursor
            return Qt.ArrowCursor
        }
        function resizedFrame(frame, edges, dx, dy) {
            let left = frame.x, top = frame.y
            let right = left + frame.width, bottom = top + frame.height
            if (edges & Qt.LeftEdge) left = Math.min(left + dx, right - 420)
            if (edges & Qt.RightEdge) right = Math.max(right + dx, left + 420)
            if (edges & Qt.TopEdge) top = Math.min(top + dy, bottom - 320)
            if (edges & Qt.BottomEdge) bottom = Math.max(bottom + dy, top + 320)
            return Qt.rect(left, top, right - left, bottom - top)
        }
        function resizeChat(mouse) {
            if (!overlay.visible || !overlay.chat) return
            const pos = mapToGlobal(mouse.x, mouse.y)
            overlay.chat.frameGeometry = resizedFrame(initialFrame, resizeEdges,
                Math.round(pos.x - initialPointer.x), Math.round(pos.y - initialPointer.y))
        }
        function confirmDrag(reply, buttons) {
            // Ignore late replies after release, cancellation, or another press.
            if (reply && reply === serial && (buttons & Qt.LeftButton)) {
                dragging = true
                moveChat()
            }
        }
        function moveChat() {
            if (!overlay.visible || !overlay.chat)
                return
            moveTarget(overlay.chat)
        }
        function moveTarget(chat) {
            const x = Math.round(latest.x - grabOffset.x)
            const y = Math.round(latest.y - grabOffset.y)
            if (x !== chat.x || y !== chat.y)
                chat.frameGeometry = Qt.rect(x, y, chat.width, chat.height)
        }
        function stopDrag() {
            dragging = false
            resizeEdges = 0
            ++serial
        }
        onVisibleChanged: if (!visible) stopDrag()
        anchors.fill: parent
        hoverEnabled: true
        acceptedButtons: Qt.LeftButton | Qt.RightButton | Qt.MiddleButton
        function deliver(kind, x, y, button, dx, dy) {
            pointer.arguments = [JSON.stringify([kind, x, y, button, dx, dy]),
                                 kind === "down" && button === Qt.LeftButton ? serial : 0]
            pointer.call()
        }
        onPressed: mouse => {
            if (!overlay.chat) return
            if (mouse.button === Qt.LeftButton) {
                stopDrag()
                resizeEdges = overlay.chat.resizeable ? hoverEdges : 0
                if (resizeEdges) {
                    const w = overlay.chat
                    initialFrame = Qt.rect(w.x, w.y, w.width, w.height)
                    initialPointer = mapToGlobal(mouse.x, mouse.y)
                    return
                }
                grabOffset = Qt.point(mouse.x, mouse.y)
                latest = mapToGlobal(mouse.x, mouse.y)
            }
            deliver("down", mouse.x, mouse.y, mouse.button, 0, 0)
        }
        onReleased: mouse => {
            if (resizeEdges && mouse.button === Qt.LeftButton) {
                resizeChat(mouse)
                stopDrag()
                return
            }
            if (mouse.button === Qt.LeftButton)
                stopDrag()
            deliver("up", mouse.x, mouse.y, mouse.button, 0, 0)
        }
        onPositionChanged: mouse => {
            if (resizeEdges) {
                if (mouse.buttons & Qt.LeftButton) resizeChat(mouse)
                return
            }
            latest = mapToGlobal(mouse.x, mouse.y)
            if (dragging && (mouse.buttons & Qt.LeftButton))
                moveChat()
            else
                deliver("move", mouse.x, mouse.y, mouse.buttons, 0, 0)
        }
        onExited: deliver("exit", mouseX, mouseY, pressedButtons, 0, 0)
        onCanceled: {
            if (!resizeEdges) deliver("up", -1, -1, Qt.LeftButton, 0, 0)
            stopDrag()
        }
        onWheel: wheel => {
            deliver("wheel", wheel.x, wheel.y, 0, wheel.angleDelta.x, wheel.angleDelta.y)
            wheel.accepted = true
        }
    }
}
