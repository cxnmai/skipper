pragma ComponentBehavior: Bound
import QtQuick
import QtQuick.Controls
import QtQuick.Layouts
import Quickshell
import Quickshell.Io
import Quickshell.Wayland
import "pond" as Pond

ShellRoot {
  id: root
  property string output: Quickshell.env("SKIPPER_OUTPUT")
  property bool shown: Quickshell.env("SKIPPER_HIDDEN") !== "1"
  property bool editing: true
  property bool menu: false
  property bool signedIn: false
  property bool chatgpt: true
  property string account: ""
  property bool canMic: false
  property bool hasInk: false
  property bool systemAudio: false
  property bool wake: false
  property string phase: "idle"
  property bool working: false
  property bool paused: false
  property bool mic: false
  property real level: 0
  property bool ink: true
  property string status: ""
  property string reply: ""
  property string error: ""
  property string usage: ""
  property bool hasHistory: false
  property string history: ""
  property bool historyOpen: false
  property var confirmation: null
  property string agent: ""
  // How the panel looked before an agent's request took it over.
  property var before: null
  readonly property bool active: phase === "connecting" || phase === "connected"
  readonly property bool busy: active || phase === "login"
  readonly property bool compact: !editing && active && !menu && !confirmation && !error
  // A short status fits in the bar. A longer one opens it.
  readonly property bool brief: compact && !paused && status.length > 0 && status.length <= 36
  readonly property bool typing: editing && signedIn && !confirmation && phase !== "login"
  readonly property string caption: brief ? status : paused ? "Paused" : phase === "connecting" ? "Connecting"
    : phase === "login" ? "Signing in" : agent ? "Working for " + agent
    : working ? "Working" : mic ? "Listening" : "Skipper"

  function send(command, fields = {}) {
    if (!channel.connected) return
    fields.command = command
    channel.write(JSON.stringify(fields) + "\n")
    channel.flush()
  }
  // Skydive must not see or use this panel. Tell Skipper where it is, in
  // fractions of the display, and whether it takes the keyboard or lets
  // clicks through.
  property int passing: 0
  property int passed: 0
  onPassingChanged: { passed = 0; if (passing) passage.restart(); else passage.stop() }
  // Long enough for niri to apply the change.
  Timer { id: passage; interval: 50; onTriggered: root.passed = root.passing }
  readonly property var shield: {
    const {width, height} = window.screen
    const left = (width - popup.width) / 2 + panel.x, shadow = 16
    const at = (edge, size) => Math.max(0, Math.min(1, edge / size))
    return {
      output: window.screen.name,
      left: window.visible ? at(left - shadow, width) : 0,
      top: window.visible ? at(panel.y - shadow, height) : 0,
      right: window.visible ? at(left + panel.width + shadow, width) : 0,
      bottom: window.visible ? at(panel.y + panel.height + shadow, height) : 0,
      anchor: [Math.floor((width - window.width) / 2), window.margins.top],
      keyboard: shown && (typing || keys.Window.active),
      passing: passed
    }
  }
  onShieldChanged: send("panel", Object.assign({}, shield))
  function expand() {
    shown = true
    editing = true
    if (before) before = {shown, editing}
    if (typing) Qt.callLater(() => editor.forceActiveFocus())
  }
  function minimize() {
    menu = false
    editing = false
    if (!busy && !wake) shown = false
  }
  function submit() {
    if (typing && editor.text.trim()) send("submit", {text: editor.text.trim()})
  }
  function voice() {
    if (!canMic || !signedIn || confirmation) return
    send("mic", {enabled: !mic})
  }
  function receive(update) {
    if (update.pointer) {
      output = pointer.output = update.pointer.output ?? output
      pointer.point(update.pointer)
      return
    }
    if ("pass" in update) {
      passing = update.pass
      return
    }
    if (update.activate) {
      const toggle = shown && editing && output === update.activate
      output = update.activate
      if (toggle) minimize(); else expand()
    }
    if (update.agent) {
      output = update.output
      agent = update.agent
      before = {shown, editing}
    }
    if (update.state) {
      phase = update.state
      if (phase === "idle") {
        mic = working = paused = false
        level = 0
        status = ""
        confirmation = null
        if (before) {
          shown = before.shown
          // Don't flash the composer while the panel fades out.
          if (shown) editing = before.editing
          before = null
          agent = error = ""
        } else expand()
      } else if (phase === "connecting" || phase === "login") {
        pointer.output = output
        error = reply = status = ""
        menu = editing = false
        shown = true
      }
    }
    if (update.submitted) {
      editor.clear()
      error = reply = status = ""
      menu = editing = false
      working = true
    }
    for (const key of ["signedIn", "account", "chatgpt", "canMic", "systemAudio", "wake", "hasInk", "mic", "ink", "paused", "working", "level", "status", "usage", "reply", "confirmation", "hasHistory", "history"])
      if (key in update) root[key] = update[key]
    if ("error" in update) error = update.error || ""
    if (update.confirmation || error) { shown = true; menu = false }
    if (update.mic) editing = false
    // An agent's request can arrive first. Its session must keep the keyboard.
    if (update.signedIn && shown && phase === "idle") expand()
    if (update.status) statusTimeout.restart()
    // Many requests end without a `computer.stop`. A new request keeps
    // "Working" up until its first command arrives.
    if (update.submitted || update.agent) quiet.stop()
    else if (update.working) quiet.restart()
  }

  Socket {
    id: channel
    path: Quickshell.env("SKIPPER_SOCKET")
    connected: true
    onConnectionStateChanged: if (connected) root.shieldChanged(); else Qt.quit()
    parser: SplitParser { onRead: data => root.receive(JSON.parse(data)) }
  }
  Timer { id: quiet; interval: 4000; onTriggered: root.working = false }
  Timer { id: statusTimeout; interval: 6500; onTriggered: if (root.phase !== "login") root.status = "" }
  onMenuChanged: if (!menu) historyOpen = false

  component LabelText: Text {
    color: Pond.Theme.colors.text
    font.family: Pond.Theme.fontFamily
    font.pixelSize: 14
    textFormat: Text.PlainText
    verticalAlignment: Text.AlignVCenter
  }
  component Action: AbstractButton {
    id: action
    required property string label
    property bool primary: false
    Accessible.name: label
    hoverEnabled: true
    implicitWidth: contentItem.implicitWidth + 24
    implicitHeight: 32
    focusPolicy: Qt.TabFocus
    HoverHandler { cursorShape: Qt.PointingHandCursor }
    background: Rectangle {
      radius: 16
      color: action.primary ? Pond.PanelStyle.accent : action.hovered ? Pond.PanelStyle.controlHover : Pond.PanelStyle.controlFill
      opacity: action.down ? 0.65 : 1
      border.color: Pond.PanelStyle.accent
      border.width: action.visualFocus ? 1 : 0
      Behavior on color { ColorAnimation { duration: Pond.PanelStyle.controlDuration } }
    }
    contentItem: LabelText {
      text: action.label
      font.pixelSize: 13
      font.weight: Font.Medium
      horizontalAlignment: Text.AlignHCenter
      color: action.primary ? Pond.PanelStyle.accentText : Pond.Theme.colors.text
    }
  }

  Pointer {
    id: pointer
    live: root.active
    ink: root.ink
  }

  // A dot behind the panel, which is a popup of it. With `block-out-from`
  // niri paints the dot black in captures and leaves out its popups, so
  // Skydive sees what is behind the panel. Skipper looks for the black dot to
  // tell whether that rule is set, so the dot must have another color.
  PanelWindow {
    id: window
    screen: Quickshell.screens.find(s => s.name === root.output) ?? Quickshell.screens[0]
    anchors.top: true
    margins.top: Pond.Theme.sidebarOuterMargin + 25
    implicitWidth: 2
    implicitHeight: 2
    color: "#808080"
    visible: popup.reveal > 0
    WlrLayershell.namespace: "skipper-panel"
    WlrLayershell.layer: WlrLayer.Overlay
    WlrLayershell.exclusionMode: ExclusionMode.Ignore
    // niri drops focus on an Exclusive → OnDemand transition. Release it
    // when the composer closes, before the agent starts sending input.
    WlrLayershell.keyboardFocus: !root.shown ? WlrKeyboardFocus.None
        : root.typing ? WlrKeyboardFocus.Exclusive
        : root.menu || root.confirmation ? WlrKeyboardFocus.OnDemand : WlrKeyboardFocus.None
    // Popups never get the keyboard, so pass on what arrives here.
    Item {
      id: keys
      focus: true
      Keys.forwardTo: [panel.Window.activeFocusItem ?? editor, panel]
    }
  }

  PopupWindow {
    id: popup
    anchor.window: window
    anchor.rect.x: (window.width - width) / 2
    anchor.rect.y: -window.margins.top
    anchor.adjustment: PopupAdjustment.None
    implicitWidth: Math.min(548, window.screen.width)
    // Room for the tallest panel, so that it never has to be resized.
    implicitHeight: 440
    color: "transparent"
    visible: window.visible
    mask: root.passing ? closed : open
    Region { id: open; item: panel; radius: panel.radius }
    Region { id: closed }
    // Wayland blur regions use whole logical pixels. Keep their stair-stepped
    // corners inside the antialiased outline, independent of the input mask.
    BackgroundEffect.blurRegion: Pond.Theme.translucent && reveal > Pond.PanelStyle.blurRevealOpacity
        ? panelBlur : null
    Region {
      id: panelBlur
      readonly property int inset: 1
      x: panel.x + inset
      y: panel.y + inset
      width: panel.width - 2 * inset
      height: panel.height - 2 * inset
      radius: panel.radius - inset
    }
    property real reveal: 0
    Component.onCompleted: reveal = Qt.binding(() => root.shown ? 1 : 0)
    Behavior on reveal { Pond.Motion { duration: Pond.PanelStyle.openDuration } }

    Pond.Shadow {
      anchors.fill: panel
      opacity: panel.opacity
      cornerRadius: panel.radius
      shadows: Pond.PanelStyle.frontShadows
    }
    Pond.PanelBackground {
      id: panel
      anchors.horizontalCenter: parent.horizontalCenter
      y: Pond.Theme.sidebarOuterMargin - 54 * (1 - popup.reveal)
      opacity: popup.reveal
      // Show focus in here as if this window had the keyboard.
      readonly property Item content: Window.contentItem
      onContentChanged: if (content) content.focus = true
      width: Math.min(popup.width - 22, root.compact && !detail.visible
          ? Math.min(424, Math.max(258 + (root.agent ? 96 : 0), headline.implicitWidth + 150) + (root.mic ? 34 : 0)) : root.signedIn || root.menu || detail.visible ? 424 : 330)
      height: 52 + (detail.visible ? detail.implicitHeight + 14 : 0)
      radius: height > 56 ? Pond.PanelStyle.radius : 26
      Behavior on width { Pond.Motion {} }
      Behavior on height { Pond.Motion { duration: Pond.PanelStyle.openDuration } }
      Behavior on radius { Pond.HoverAnimation {} }
      Keys.onPressed: event => {
        if (event.key === Qt.Key_Escape) {
          if (root.confirmation) root.send("confirm", {id:root.confirmation.id, approved:false})
          else if (root.menu) root.menu = false
          else if (editor.text) editor.clear()
          else root.minimize()
        } else if (event.key === Qt.Key_D && (event.modifiers & Qt.ControlModifier)) root.voice()
        else return
        event.accepted = true
      }
      RowLayout {
        id: bar
        anchors { left: parent.left; right: parent.right; top: parent.top; leftMargin: 6; rightMargin: 9 }
        height: 52
        spacing: 4
        AbstractButton {
          id: badge
          implicitWidth: 40; implicitHeight: 40
          Accessible.name: "Skipper menu"
          hoverEnabled: true
          focusPolicy: Qt.TabFocus
          HoverHandler { cursorShape: Qt.PointingHandCursor }
          background: Rectangle { radius: 20; color: badge.hovered || root.menu ? Pond.PanelStyle.controlHover : "transparent" }
          contentItem: Item {
            Sailboat {
              anchors.centerIn: parent
              activity: root.confirmation || root.error ? Sailboat.Attention
                  : root.paused ? Sailboat.Paused
                  : root.working || root.phase === "connecting" || root.phase === "login" ? Sailboat.Working
                  : Sailboat.Ready
              scale: badge.hovered ? 1.08 : 0.92
              Behavior on scale { Pond.HoverAnimation {} }
            }
          }
          onClicked: if (!root.confirmation) root.menu = !root.menu
        }
        Item {
          Layout.fillWidth: true
          Layout.fillHeight: true
          clip: true
          LabelText {
            id: headline
            anchors.fill: parent
            visible: !root.typing || !editor.text
            text: root.confirmation ? "Review action" : root.typing ? (root.active ? "Add a follow-up" : "Ask Skipper") : root.caption
            font.pixelSize: 16
            font.weight: root.typing ? Font.Normal : Font.Medium
            opacity: root.typing ? 0.64 : 1
            elide: Text.ElideRight
          }
          TextInput {
            id: editor
            anchors.fill: parent
            visible: root.typing
            focus: visible
            font.family: Pond.Theme.fontFamily
            font.pixelSize: 16
            verticalAlignment: TextInput.AlignVCenter
            color: Pond.Theme.colors.text
            selectionColor: Pond.Theme.colors.selection
            selectedTextColor: Pond.PanelStyle.accentText
            maximumLength: 12000
            Accessible.name: "Ask Skipper"
            // Text inputs take Ctrl+D for Delete, so catch it first.
            Keys.onPressed: event => {
              if (event.key !== Qt.Key_D || !(event.modifiers & Qt.ControlModifier)) return
              root.voice()
              event.accepted = true
            }
            onAccepted: root.submit()
            onTextEdited: root.error = ""
          }
          MouseArea {
            anchors.fill: parent
            visible: !root.typing && root.active && !root.confirmation
            cursorShape: Qt.IBeamCursor
            onClicked: root.expand()
          }
        }
        Row {
          visible: root.mic && !root.confirmation
          spacing: 2
          Layout.rightMargin: 4
          Repeater {
            model: 5
            Rectangle {
              required property int index
              anchors.verticalCenter: parent.verticalCenter
              width: 3; radius: 1.5
              height: 4 + Math.min(1, root.level * 2.6) * [7, 13, 20, 11, 6][index]
              color: Pond.PanelStyle.accent
              Behavior on height { Pond.HoverAnimation { duration: 75 } }
            }
          }
        }
        Action {
          label: "Sign in with ChatGPT"
          visible: !root.signedIn && root.phase === "idle"
          onClicked: root.send("login")
        }
        Tool {
          visible: root.signedIn && root.canMic && !root.confirmation && root.phase !== "login"
          label: root.mic ? "Mute microphone" : "Use voice"
          glyph: root.mic ? "assets/mic-live.svg" : "assets/mic.svg"
          highlight: root.mic
          onClicked: root.voice()
        }
        Tool {
          visible: root.typing && editor.text.trim().length > 0
          label: "Send"
          glyph: "assets/send.svg"
          highlight: true
          onClicked: root.submit()
        }
        Tool {
          visible: root.phase === "connected" && !root.confirmation
          label: root.paused ? "Resume actions" : "Pause actions"
          glyph: root.paused ? "assets/play.svg" : "assets/pause.svg"
          onClicked: root.send("pause", {paused:!root.paused})
        }
        Tool {
          visible: root.busy
          label: root.active ? "Stop session" : "Cancel sign-in"
          glyph: "assets/stop.svg"
          onClicked: root.send("stop")
        }
        Tool {
          visible: !root.busy || (root.editing && !root.confirmation)
          label: root.busy ? "Collapse" : "Close Skipper"
          fill: "transparent"
          glyph: "assets/close.svg"
          onClicked: if (root.busy) root.minimize(); else root.send("quit")
        }
      }
      ColumnLayout {
        id: detail
        anchors { left: parent.left; right: parent.right; top: bar.bottom; margins: 14; topMargin: 0 }
        spacing: 9
        readonly property string message: root.confirmation ? root.confirmation.title + (root.confirmation.detail ? "\n" + root.confirmation.detail : "")
            : root.error || (root.brief ? "" : root.status) || (root.menu ? (root.historyOpen ? root.history : root.usage) : root.editing || !root.hasInk || !root.ink ? root.reply : "")
        visible: !!message || root.menu || root.wake || root.systemAudio
        Rectangle { Layout.fillWidth: true; implicitHeight: 1; color: Pond.PanelStyle.outline }
        Flickable {
          id: messageView
          visible: !!detail.message
          Layout.fillWidth: true
          implicitHeight: Math.min(contentHeight, 158)
          clip: true
          contentHeight: messageText.implicitHeight
          boundsBehavior: Flickable.StopAtBounds
          ScrollBar.vertical: ScrollBar {}
          LabelText {
            id: messageText
            width: parent.width - 8
            text: detail.message
            color: root.error ? Pond.Theme.colors.errorText : Pond.Theme.colors.text
            wrapMode: Text.Wrap
            onTextChanged: messageView.contentY = 0
          }
        }
        RowLayout {
          visible: !!root.confirmation
          Layout.alignment: Qt.AlignRight
          Action { label: "Deny"; onClicked: root.send("confirm", {id:root.confirmation.id, approved:false}) }
          Action { label: "Allow"; primary: true; onClicked: root.send("confirm", {id:root.confirmation.id, approved:true}) }
        }
        LabelText {
          visible: root.wake || root.systemAudio
          font.family: Pond.Theme.plexFontFamily
          font.pixelSize: 11
          text: [root.wake ? "Wake word on" : "", root.systemAudio ? (root.active ? "Sharing system audio" : "System audio enabled") : ""].filter(Boolean).join(" · ")
        }
        RowLayout {
          visible: root.menu && !root.confirmation
          Layout.fillWidth: true
          LabelText { text: "Skipper"; font.family: Pond.Theme.titleFontFamily; font.pixelSize: 23 }
          LabelText { Layout.fillWidth: true; text: root.account; elide: Text.ElideRight; opacity: 0.65; horizontalAlignment: Text.AlignRight }
        }
        Flow {
          Layout.fillWidth: true
          spacing: 6
          visible: root.menu && !root.confirmation
          Action { label: "Usage"; visible: root.signedIn && root.chatgpt; onClicked: { root.historyOpen = false; root.usage = "Checking usage…"; root.send("usage") } }
          Action { label: "History"; visible: root.signedIn && root.hasHistory && !root.active; onClicked: { root.historyOpen = true; root.history = "Reading history…"; root.send("history") } }
          Action { label: "Sign in"; visible: root.signedIn && root.chatgpt && !root.active; onClicked: root.send("login") }
          Action { label: "Clear"; visible: root.active; onClicked: { root.send("clear"); root.menu = false } }
          Action { label: root.ink ? "Hide ink" : "Show ink"; visible: root.active && root.hasInk; onClicked: root.send("ink", {visible:!root.ink}) }
          Action { label: "Quit"; onClicked: root.send("quit") }
        }
      }
    }
  }
}
