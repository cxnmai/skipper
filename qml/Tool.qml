import QtQuick
import QtQuick.Controls
import "pond" as Pond

AbstractButton {
  id: root
  required property string label
  property url glyph
  property bool highlight: false
  property color fill: highlight ? Pond.PanelStyle.accent : Pond.PanelStyle.controlFill
  implicitWidth: 34
  implicitHeight: 34
  hoverEnabled: true
  Accessible.name: label
  focusPolicy: Qt.TabFocus
  ToolTip {
    visible: root.hovered && !root.pressed
    text: root.label
    delay: 600
    y: root.height + 12
    padding: 7
    background: Rectangle {
      radius: Pond.PanelStyle.rowRadius
      color: Pond.PanelStyle.menuSurface
      border.color: Pond.PanelStyle.menuBorder
    }
    contentItem: Text {
      text: root.label
      font.family: Pond.Theme.fontFamily
      font.pixelSize: 13
      color: Pond.Theme.colors.text
    }
  }
  HoverHandler { cursorShape: Qt.PointingHandCursor }
  background: Rectangle {
    radius: width / 2
    color: root.highlight ? root.fill : root.down ? Pond.PanelStyle.pressed : root.hovered ? Pond.PanelStyle.controlHover : root.fill
    opacity: root.highlight && root.down ? 0.8 : 1
    border.width: root.visualFocus ? 1 : 0
    border.color: Pond.PanelStyle.accent
    Behavior on color { ColorAnimation { duration: Pond.PanelStyle.controlDuration } }
  }
  contentItem: Item {
    scale: root.down ? 0.86 : 1
    Behavior on scale { Pond.HoverAnimation {} }
    Image {
      anchors.centerIn: parent
      source: root.glyph
      sourceSize: Qt.size(38, 38)
      width: 19; height: 19
      fillMode: Image.PreserveAspectFit
    }
  }
}
