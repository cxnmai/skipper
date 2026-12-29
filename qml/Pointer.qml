import QtQuick
import QtQuick.Shapes
import Quickshell
import Quickshell.Wayland
import "pond" as Pond

// Skydive's own cursor. Its clicks land at once and leave the user's cursor
// where it is, so this one can take its time without slowing anything down.
PanelWindow {
  id: window
  property bool down: false
  property int clicks: 0
  readonly property int glide: 150
  readonly property color ink: "#CBA6F7"

  // Coordinates are fractions of the display.
  function point(update) {
    const x = update.x * width, y = update.y * height
    if (!idle.running) {
      // Coming back after a pause: appear nearby rather than cross the screen.
      follow.enabled = false
      arrow.x = x + 46
      arrow.y = y + 38
      follow.enabled = true
    }
    const far = Math.abs(arrow.x - x) + Math.abs(arrow.y - y) > 3
    if (far && (arrow.toX !== x || arrow.toY !== y)) arrival.restart()
    arrow.toX = arrow.x = x
    arrow.toY = arrow.y = y
    if (update.down && !down) {
      press.restart()
      rings.itemAt(clicks++ % rings.count).ripple(x, y)
    }
    down = update.down
    idle.restart()
  }

  anchors { top: true; bottom: true; left: true; right: true }
  color: "transparent"
  mask: Region {}
  WlrLayershell.namespace: "skipper-pointer"
  WlrLayershell.layer: WlrLayer.Overlay
  WlrLayershell.exclusionMode: ExclusionMode.Ignore
  WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

  Timer { id: idle; interval: 1800 }
  Timer { id: arrival; interval: window.glide }
  QtObject { id: follow; property bool enabled: true }

  // Skydive can click again before a ripple ends, so several can play at once.
  Repeater {
    id: rings
    model: 5
    Rectangle {
      id: ring
      property real spread: 0
      property real atX: 0
      property real atY: 0
      x: atX - width / 2
      y: atY - height / 2
      width: 14 + 34 * spread
      height: width
      radius: width / 2
      color: "transparent"
      border { width: 2.5; color: window.ink }
      opacity: 0
      function ripple(x, y) {
        atX = x
        atY = y
        opacity = 0
        spreading.restart()
      }
      SequentialAnimation {
        id: spreading
        // Let the arrow land first.
        PauseAnimation { duration: arrival.running ? window.glide : 0 }
        ParallelAnimation {
          Pond.Motion { target: ring; property: "spread"; from: 0; to: 1; duration: 420 }
          NumberAnimation { target: ring; property: "opacity"; from: 0.9; to: 0; duration: 420; easing.type: Easing.InQuad }
        }
      }
    }
  }
  SequentialAnimation {
    id: press
    PauseAnimation { duration: arrival.running ? window.glide : 0 }
    NumberAnimation { target: arrow; property: "scale"; to: 0.78; duration: 70; easing.type: Easing.OutCubic }
    NumberAnimation { target: arrow; property: "scale"; to: 1; duration: 170; easing.type: Easing.OutBack }
  }

  Item {
    id: arrow
    property real toX: 0
    property real toY: 0
    width: 32
    height: 32
    // The tip marks the spot, so it also anchors the press.
    transformOrigin: Item.TopLeft
    opacity: idle.running ? 1 : 0
    Behavior on x { enabled: follow.enabled; Pond.Motion { duration: window.glide } }
    Behavior on y { enabled: follow.enabled; Pond.Motion { duration: window.glide } }
    Behavior on opacity { Pond.HoverAnimation { duration: 180 } }
    Shape {
      x: -3
      y: -3
      width: 36
      height: 36
      preferredRendererType: Shape.CurveRenderer
      ShapePath {
        fillColor: window.ink
        strokeColor: "#38224D"
        strokeWidth: 2
        joinStyle: ShapePath.RoundJoin
        // Curved like the sailboat's sails, and a little lopsided.
        PathSvg { path: "M4.6 3.2 C3.5 2.8 2.7 3.6 3.1 4.7 C5.7 12.6 8.6 20.4 12.1 28.3 C12.7 29.7 14.5 29.6 15 28.1 C15.9 25.3 16.9 22.6 18.2 20.1 C18.6 19.3 19.2 18.7 20 18.3 C22.7 17 25.5 16 28.4 15.2 C29.9 14.8 30 12.9 28.6 12.3 C20.7 8.8 12.7 5.8 4.6 3.2 Z" }
      }
    }
  }
}
