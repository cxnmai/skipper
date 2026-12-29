import QtQuick
import QtQuick.Shapes

Item {
  id: boat
  enum Activity { Ready, Working, Attention, Paused }
  required property int activity
  readonly property bool sailing: activity === Sailboat.Working
  readonly property bool flagged: activity === Sailboat.Attention
  readonly property bool furled: activity === Sailboat.Paused
  readonly property color ink: sailing ? "#CBA6F7" : flagged || furled ? "#FF9F67" : "#CBE25B"
  implicitWidth: 24
  implicitHeight: 24

  // Four held poses, like Pond’s loaders: heel, dip, heel back, rise.
  Timer {
    id: tide
    property int frame: 0
    interval: 500
    repeat: true
    running: boat.sailing && boat.visible
    onRunningChanged: frame = 0
    onTriggered: frame = (frame + 1) % 4
  }

  Shape {
    width: 24
    height: 24
    preferredRendererType: Shape.CurveRenderer
    rotation: !boat.sailing ? 0 : tide.frame === 0 ? -9 : tide.frame === 2 ? 7 : 0
    y: tide.frame === 1 ? 1 : tide.frame === 3 ? -1 : 0

    ShapePath {
      strokeWidth: -1
      fillColor: boat.ink
      // A shallow stern and a swept-up bow. The gap above is the deck.
      PathSvg { path: "M1.5 16.65 C7.8 17.08 15.65 16.75 22.52 14.7 C23.15 14.51 23.53 15.05 23.21 15.65 C20.8 20.13 16.49 22.13 10.48 22.13 C5.83 22.13 2.8 20.75 0.97 17.68 C0.63 17.11 0.9 16.61 1.5 16.65 Z" }
    }
    ShapePath {
      strokeWidth: -1
      fillColor: boat.ink
      PathSvg {
        path: boat.furled
          ? "M12 5.3 Q12 4.35 12.95 4.35 Q13.9 4.35 13.9 5.3 L13.9 13.45 Q13.9 14.48 12.84 14.56 Q8.6 14.94 4.52 14.68 Q3.41 14.6 4.09 13.7 C5.97 11.23 9.4 10.46 12 9.42 Z M15.7 10.23 Q15.7 9.42 16.52 9.82 Q19.27 11.03 20.54 12.53 Q21.12 13.2 20.23 13.43 L16.46 14.13 Q15.7 14.25 15.7 13.48 Z"
          : boat.flagged
          ? "M12.33 5.08 Q13.22 4.39 13.12 5.55 L12.41 13.42 Q12.31 14.54 11.1 14.61 Q7.62 14.87 3.75 14.59 Q2.79 14.5 3.1 13.52 C4.37 9.28 9.24 7.49 12.33 5.08 Z M14.94 1.41 C17.8 -0.19 20.62 3.13 23.11 2.12 Q23.95 1.78 23.57 2.7 C21.2 7.58 18.02 3.97 15.14 5.28 Q14.36 5.65 14.42 4.7 L14.6 2.17 Q14.63 1.6 14.94 1.41 Z"
          : "M12.94 1.23 C13.48 0.76 14.04 1.13 13.91 1.86 C13.23 5.66 12.84 9.63 12.49 13.35 Q12.39 14.51 11.18 14.61 Q7.47 14.9 3.7 14.56 Q2.73 14.46 2.9 13.42 C3.86 7.6 9.6 4.12 12.94 1.23 Z"
      }
      PathSvg {
        path: boat.furled ? "" : "M15.95 6.14 C17.35 8.87 19.94 9.83 20.99 12.03 Q21.34 12.76 20.49 13.02 Q17.96 13.82 15.18 14.15 Q14.23 14.28 14.34 13.31 L15.02 6.35 Q15.14 5.02 15.95 6.14 Z"
      }
    }
  }
}
