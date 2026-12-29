pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Shapes
import Quickshell
import Quickshell.Wayland
import "pond" as Pond

// Skydive's own cursor: a leaf drifting on the pond. It swings behind its tip,
// leaves a wake, and a lily pad opens where it clicks. Its clicks land at once
// and leave the user's cursor where it is, so none of this slows anything down.
PanelWindow {
  id: window
  // Whether a session is running, and the display it last pointed at.
  property bool live: false
  property bool ink: true
  property string output
  // The leaf rests where it last pointed, and a while longer once the session ends.
  property bool shown: false
  property bool down: false
  property int clicks: 0
  property int drops: 0
  property point lastDrop
  readonly property int glide: 170
  readonly property color lavender: "#D1C9FF"
  readonly property color plum: "#643957"

  // Coordinates are fractions of the display.
  function point(update) {
    // The window may still be moving here from another display.
    const x = update.x * screen.width, y = update.y * screen.height
    if (!shown) {
      // Appearing: drift in from nearby, not across the screen.
      follow.enabled = false
      leaf.x = x + 52
      leaf.y = y + 40
      lastDrop = Qt.point(leaf.x, leaf.y)
      follow.enabled = true
      shown = true
    }
    const dx = x - leaf.x, dy = y - leaf.y
    if (Math.hypot(dx, dy) > 3 && (leaf.toX !== x || leaf.toY !== y)) arrival.restart()
    if (Math.hypot(dx, dy) > 24) {
      // The body rests 45° below the tip and trails away from the motion.
      const turn = Math.atan2(-dy, -dx) * 180 / Math.PI - 45
      swing.lean = Math.max(-58, Math.min(58, ((turn + 540) % 360) - 180))
      swing.restart()
    }
    leaf.toX = leaf.x = x
    leaf.toY = leaf.y = y
    if (update.down && !down) {
      press.restart()
      pads.itemAt(clicks++ % pads.count).open(x, y)
    }
    down = update.down
  }
  function wake() {
    if (!follow.enabled || !shown) return
    if (Math.hypot(leaf.x - lastDrop.x, leaf.y - lastDrop.y) < 38) return
    lastDrop = Qt.point(leaf.x, leaf.y)
    ripples.itemAt(drops++ % ripples.count).spread(leaf.x, leaf.y)
  }

  onOutputChanged: shown = false
  onLiveChanged: {
    down = false
    if (live) linger.stop(); else linger.restart()
  }
  screen: Quickshell.screens.find(s => s.name === output) ?? Quickshell.screens[0]
  visible: ink && (live || leaf.opacity > 0)
  anchors { top: true; bottom: true; left: true; right: true }
  color: "transparent"
  mask: Region {}
  WlrLayershell.namespace: "skipper-pointer"
  WlrLayershell.layer: WlrLayer.Overlay
  WlrLayershell.exclusionMode: ExclusionMode.Ignore
  WlrLayershell.keyboardFocus: WlrKeyboardFocus.None

  Timer { id: linger; interval: 4000; onTriggered: window.shown = false }
  Timer { id: arrival; interval: window.glide }
  QtObject { id: follow; property bool enabled: true }

  // A ring on the water: light, with a plum edge so it shows on white too.
  component Ring: Rectangle {
    id: ring
    property real size: 0
    width: size
    height: size
    x: -size / 2
    y: -size / 2
    radius: size / 2
    color: "transparent"
    border { width: 3; color: Qt.alpha(window.plum, 0.45) }
    Rectangle {
      anchors { fill: parent; margins: 0.75 }
      radius: width / 2
      color: "transparent"
      border { width: 1.5; color: window.lavender }
    }
  }

  Repeater {
    id: ripples
    model: 10
    Item {
      id: ripple
      opacity: 0
      // Seen at an angle, like the surface of a pond.
      transform: Scale { yScale: 0.62 }
      function spread(x, y) {
        ripple.x = x + 11
        ripple.y = y + 13
        spreading.restart()
      }
      Ring { id: wave }
      ParallelAnimation {
        id: spreading
        Pond.Motion { target: wave; property: "size"; from: 6; to: 26; duration: 620 }
        NumberAnimation { target: ripple; property: "opacity"; from: 0.6; to: 0; duration: 620; easing.type: Easing.InQuad }
      }
    }
  }

  // Skydive can click again before a pad closes, so several can be open. They
  // close quickly because Skydive sees them too, on top of what it clicked.
  Repeater {
    id: pads
    model: 5
    Item {
      id: pad
      function open(x, y) {
        pad.x = x
        pad.y = y
        lily.opacity = inner.opacity = outer.opacity = 0
        opening.restart()
      }
      Ring { id: outer; opacity: 0 }
      Ring { id: inner; opacity: 0 }
      Shape {
        id: lily
        // No size of its own, so it grows and turns around the click.
        width: 0
        height: 0
        opacity: 0
        preferredRendererType: Shape.CurveRenderer
        ShapePath {
          fillColor: "#CBE25B"
          strokeColor: "#5E7A1E"
          strokeWidth: 1.5
          joinStyle: ShapePath.RoundJoin
          // The notch meets at the click and opens away from the leaf.
          PathSvg { path: "M0 0 L9.96 -6.69 A12 12 0 1 1 3.1 -11.59 Z" }
        }
      }
      SequentialAnimation {
        id: opening
        // Let the leaf land first.
        PauseAnimation { duration: arrival.running ? window.glide : 0 }
        ParallelAnimation {
          NumberAnimation { target: lily; property: "scale"; from: 0.2; to: 1; duration: 260; easing.type: Easing.OutBack }
          Pond.Motion { target: lily; property: "rotation"; from: -70; to: 0; duration: 420 }
          SequentialAnimation {
            PropertyAction { target: lily; property: "opacity"; value: 0.92 }
            PauseAnimation { duration: 150 }
            NumberAnimation { target: lily; property: "opacity"; to: 0; duration: 170; easing.type: Easing.InQuad }
          }
          Pond.Motion { target: inner; property: "size"; from: 16; to: 44; duration: 520 }
          NumberAnimation { target: inner; property: "opacity"; from: 1; to: 0; duration: 520; easing.type: Easing.InQuad }
          SequentialAnimation {
            PauseAnimation { duration: 110 }
            ParallelAnimation {
              Pond.Motion { target: outer; property: "size"; from: 20; to: 68; duration: 620 }
              NumberAnimation { target: outer; property: "opacity"; from: 0.7; to: 0; duration: 620; easing.type: Easing.InQuad }
            }
          }
        }
      }
    }
  }

  SequentialAnimation {
    id: press
    PauseAnimation { duration: arrival.running ? window.glide : 0 }
    NumberAnimation { target: leaf; property: "scale"; to: 0.76; duration: 70; easing.type: Easing.OutCubic }
    NumberAnimation { target: leaf; property: "scale"; to: 1; duration: 240; easing.type: Easing.OutBack }
  }
  SequentialAnimation {
    id: swing
    property real lean: 0
    NumberAnimation { target: leaf; property: "rotation"; to: swing.lean; duration: 80; easing.type: Easing.OutQuad }
    NumberAnimation { target: leaf; property: "rotation"; to: 0; duration: 620; easing { type: Easing.OutBack; overshoot: 2.6 } }
  }

  Item {
    id: leaf
    property real toX: 0
    property real toY: 0
    // The tip marks the spot, so everything turns and shrinks around it.
    transformOrigin: Item.TopLeft
    opacity: window.shown ? 1 : 0
    // Both change in one frame. Wait for the pair.
    onXChanged: Qt.callLater(window.wake)
    onYChanged: Qt.callLater(window.wake)
    Behavior on x { enabled: follow.enabled; Pond.Motion { duration: window.glide } }
    Behavior on y { enabled: follow.enabled; Pond.Motion { duration: window.glide } }
    Behavior on opacity { Pond.HoverAnimation { duration: 180 } }
    Shape {
      scale: 1.3
      transformOrigin: Item.TopLeft
      preferredRendererType: Shape.CurveRenderer
      ShapePath {
        strokeWidth: -1
        fillColor: window.plum
        PathSvg { path: "M1.2 1 C0.4 0.7 -0.2 1.3 0.1 2.2 C1.6 7.2 1.9 13.6 6.2 19.2 C9.6 23.6 15.2 26.6 20.4 24.6 C24.6 23 26.6 18.6 25.6 14 C24.2 7.6 17.4 3.6 11 2.4 C7.6 1.8 4.2 1.9 1.2 1 Z" }
      }
      ShapePath {
        strokeWidth: -1
        fillColor: window.lavender
        PathSvg { path: "M4.6 3.4 C6 9 6.6 13.6 9.6 17.6 C12.2 21 16 23 19.4 22.4 C16.4 15.6 11.6 9 4.6 3.4 Z" }
      }
      ShapePath {
        strokeWidth: -1
        fillColor: "#B7A6F5"
        PathSvg { path: "M6.8 3.6 C13.6 8.8 18.4 15 21.4 21.4 C23.6 19.8 24.2 17 23.4 14 C21.8 8.4 14 4 6.8 3.6 Z" }
      }
    }
  }
}
