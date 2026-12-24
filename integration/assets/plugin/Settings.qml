import QtQuick
import QtQuick.Controls
import Quickshell
import Quickshell.Hyprland
import Quickshell.Io
import Quickshell.Wayland
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Omafaze settings. Created on demand by Service.qml (omarchy-shell omafaze
// settings) and destroyed again when closed, so it holds no memory at rest.
// Every privileged change goes through `pkexec omafaze ...`: the shell itself
// never writes the root-owned configuration.
Item {
  id: root

  signal closed()

  property string view: "main"
  property var status: ({})
  property bool loaded: false
  property string message: ""
  property bool messageIsError: false

  property bool barWidgetAvailable: false
  property bool barWidgetEnabled: false

  property var enrollFilled: []
  property var enrollPreview: []
  property string enrollHint: ""
  property string enrollPhase: "idle"

  property string testState: "idle"
  property string testText: ""
  property string testDetail: ""
  // Set while the window waits for the camera to be released before it goes.
  property bool closing: false
  // Index of the appearance whose name is being edited, or -1.
  property int renaming: -1

  property string fontFamily: Style.font.menuFamily
  property color background: Commons.Color.menu.background
  property color foreground: Commons.Color.menu.text
  property color accent: Commons.Color.accent
  property color errorColor: Commons.Color.urgent
  // Keep status accents legible on muted or monochrome themes (6:1 contrast
  // target from omaFace PR #7); otherwise fall back to full foreground text.
  function luminance(c) {
    function chan(v) { return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4) }
    return 0.2126 * chan(c.r) + 0.7152 * chan(c.g) + 0.0722 * chan(c.b)
  }
  function contrastRatio(a, b) {
    var la = luminance(a), lb = luminance(b)
    return (Math.max(la, lb) + 0.05) / (Math.min(la, lb) + 0.05)
  }
  readonly property color statusAccent: contrastRatio(accent, background) >= 6.0 ? accent : foreground
  readonly property color statusError: contrastRatio(errorColor, background) >= 6.0 ? errorColor : foreground
  property var borderSpec: Border.surfaceSpec("menu", "border", Commons.Color.menu.border, Math.max(1, Style.space(2)))
  readonly property int pad: Style.spacing.panelPadding
  readonly property int cardWidth: Math.min(Style.space(520), Math.max(Style.space(320), panel.width - Style.gapsOut * 2))
  readonly property int maxCardHeight: Math.max(Style.space(320), panel.height - Style.gapsOut * 2 - Style.space(24))
  // Opened from the keyboard or the launcher, so it belongs on the monitor
  // Hyprland has focused (as Omarchy's own panels do); picked once, so it
  // does not follow focus around while it is open.
  property var targetScreen: focusedScreen()

  readonly property var appearances: Array.isArray(status.appearances) ? status.appearances : []
  readonly property int maxAppearances: status.maxAppearances || 3
  // No IR camera found: the regular webcam, which also checks every scan for
  // a photo or a screen (and, if asked for, random head turns).
  readonly property bool webcam: status.cameraKind === "webcam"
  readonly property var places: status.places || ({})
  readonly property bool authPending: actionProc.running || (enrollProc.running && enrollPhase === "auth")
  // Login is offered when greetd or SDDM is active.
  readonly property var visiblePlaceRows: placeRows.filter(function(row) {
    return row.key !== "login" || status.loginSupported !== false
  })
  // Each place, and what using it is like with the IR camera or a webcam.
  readonly property var placeRows: [
    { key: "lock", label: "Lock screen", ir: "When you wake the screen", webcam: "Wake the screen, then a few head turns" },
    { key: "login", label: "Login screen", ir: "At boot; Enter on the empty field scans again", webcam: "At boot, with a few head turns" },
    { key: "sudo", label: "sudo in terminals", ir: "Press Enter at the prompt to use your face", webcam: "Press Enter, then a few head turns" },
    { key: "polkit", label: "System prompts", ir: "Click or press Enter to use your face", webcam: "Click or press Enter, then a few head turns" }
  ]

  function focusedScreen() {
    var monitor = Hyprland.focusedMonitor
    var name = monitor ? String(monitor.name || "") : ""
    for (var i = 0; i < Quickshell.screens.length; i++)
      if (Quickshell.screens[i].name === name) return Quickshell.screens[i]
    return Quickshell.screens[0]
  }

  function placeDetail(row) {
    if (row.key === "login" && status.autologin === true) {
      var mgr = status.loginManager === "greetd" ? "greetd" : (status.loginManager === "sddm" ? "SDDM" : "Your login manager")
      return "Skipped: " + mgr + " signs you in automatically"
    }
    return webcam && status.headTurns === true ? row.webcam : row.ir
  }

  function refresh() {
    if (!statusProc.running) statusProc.running = true
    if (!barStatusProc.running) barStatusProc.running = true
  }

  function toggleBarWidget() {
    if (barToggleProc.running || !barWidgetAvailable) return
    var enable = !root.barWidgetEnabled
    barToggleProc.okText = enable ? "Added Omafaze to the top bar" : "Removed Omafaze from the top bar"
    barToggleProc.command = enable
      ? ["omarchy", "bar", "put", "io.github.palprateek.omafaze.bar", "--section", "right"]
      : ["omarchy", "plugin", "disable", "io.github.palprateek.omafaze.bar"]
    barToggleProc.running = true
  }

  function scrollBodyBy(delta) {
    if (!bodyFlick.interactive) return
    var bottom = bodyFlick.originY + Math.max(0, bodyFlick.contentHeight - bodyFlick.height)
    bodyFlick.contentY = Math.max(bodyFlick.originY, Math.min(bottom, bodyFlick.contentY + delta))
  }

  function say(text, isError) {
    message = text
    messageIsError = !!isError
    messageTimer.restart()
  }

  function run(args, okText) {
    if (actionProc.running || enrollProc.running) return
    actionProc.okText = okText || ""
    actionProc.command = ["pkexec", "@PREFIX@/bin/omafaze"].concat(args)
    actionProc.running = true
  }

  function startEnroll() {
    if (actionProc.running || enrollProc.running) return
    enrollFilled = []
    enrollPreview = []
    enrollHint = "Waiting for authorization…"
    enrollPhase = "auth"
    view = "enroll"
    var args = ["pkexec", "@PREFIX@/bin/omafaze", "enroll", "--ui"]
    if (appearances.length > 0) args = args.concat(["--name", "Appearance " + (appearances.length + 1)])
    enrollProc.command = args
    enrollProc.stdinEnabled = true
    enrollProc.running = true
  }

  // Enrollment runs as root (pkexec), so a signal from the shell cannot stop
  // it; closing its stdin can, and the engine turns the camera off at once.
  function stopEnroll() {
    if (!enrollProc.running) return
    enrollProc.stdinEnabled = false
    enrollProc.running = false
  }

  function startRename(index) {
    if (actionProc.running) return
    renaming = index
  }

  function finishRename(index, text) {
    var name = String(text || "").trim()
    var old = appearances[index] ? String(appearances[index].name || "") : ""
    renaming = -1
    Qt.callLater(function() { keyCatcher.forceActiveFocus() })
    if (name === "" || name === old) return
    run(["rename", String(index + 1), name], "Renamed to " + name)
  }

  function cancelRename() {
    renaming = -1
    Qt.callLater(function() { keyCatcher.forceActiveFocus() })
  }

  function startTest() {
    if (testProc.running) return
    testState = "scanning"
    testText = "Look at the screen…"
    testDetail = ""
    view = "test"
    testProc.running = true
  }

  function back() {
    if (view === "enroll" && enrollProc.running) {
      stopEnroll()
      enrollPhase = "idle"
    }
    if (view === "test" && testProc.running) testProc.running = false
    if (view !== "main") {
      view = "main"
      refresh()
      Qt.callLater(function() { keyCatcher.forceActiveFocus() })
    } else {
      dismiss()
    }
  }

  function dismiss() {
    if (testProc.running) testProc.running = false
    if (enrollProc.running) {
      // Hide now, but stay alive until the engine has let go of the camera.
      closing = true
      enrollPhase = "idle"
      stopEnroll()
      closeFallback.restart()
      return
    }
    closed()
  }

  function handleEnrollLine(line) {
    var ev
    try { ev = JSON.parse(line) } catch (e) { return }
    if (ev.type === "start") {
      enrollPhase = "running"
      enrollHint = "Look straight at the screen, then slowly move your head in a small circle"
    } else if (ev.type === "frame") {
      enrollPhase = "running"
      enrollFilled = ev.filled || []
      enrollPreview = ev.preview || []
      enrollHint = ev.hint || ""
    } else if (ev.type === "done") {
      enrollPhase = "done"
      enrollHint = ev.eyes === false
        ? "Omafaze is set up. Your eyes were hard to see (glare?); if it will not unlock, turn off Require attention"
        : "Omafaze is set up"
      refresh()
    } else if (ev.type === "error") {
      enrollPhase = "error"
      enrollHint = ev.message || "Enrollment failed"
    }
  }

  function handleTestLine(line) {
    var ev
    try { ev = JSON.parse(line) } catch (e) { return }
    if (ev.type === "status") {
      if (ev.state === "nomatch") testText = "Not recognized yet…"
      else if (ev.state === "noface") testText = "Looking for a face…"
      else if (ev.state === "face") testText = "Recognizing…"
      else if (ev.state === "turn-left") testText = "\u2190  Turn your head left"
      else if (ev.state === "turn-right") testText = "Turn your head right  \u2192"
      else if (ev.state === "turn-back") testText = "Face the camera again"
    } else if (ev.type === "score") {
      var parts = []
      if (typeof ev.score === "number") parts.push("score " + ev.score.toFixed(3) + (ev.threshold ? " / " + ev.threshold.toFixed(2) : ""))
      if (typeof ev.live === "number" && ev.live >= 0) parts.push("live " + ev.live.toFixed(2))
      if (ev.streak) parts.push("streak " + ev.streak)
      if (ev.width && ev.minWidth) parts.push("w " + ev.width + "/" + ev.minWidth)
      if (ev.edge) parts.push("edge cut")
      if (ev.crowd) parts.push("2nd face")
      if (ev.held) parts.push("cooldown")
      testDetail = parts.join("  ·  ")
    } else if (ev.type === "result") {
      if (ev.result === "ok") {
        testState = "success"
        testText = "Recognized" + (ev.score ? "  ·  " + Number(ev.score).toFixed(2) : "")
      } else {
        testState = ev.result === "fail" ? "failure" : "idle"
        testText = ev.message || "Not recognized"
      }
    }
  }

  Component.onCompleted: {
    targetScreen = targetScreen  // keep the monitor it opened on
    refresh()
    Qt.callLater(function() { keyCatcher.forceActiveFocus() })
  }

  Timer {
    id: messageTimer
    interval: 4000
    onTriggered: root.message = ""
  }

  Process {
    id: statusProc
    command: ["@PREFIX@/bin/omafaze", "status", "--json"]
    stdout: StdioCollector { id: statusOut; waitForEnd: true }
    onExited: {
      try {
        root.status = JSON.parse(String(statusOut.text || "{}"))
        root.loaded = true
      } catch (e) {
        root.status = ({})
        root.say("Omafaze is not installed", true)
      }
    }
  }

  Process {
    id: barStatusProc
    command: ["omarchy", "plugin", "list", "--json"]
    stdout: StdioCollector { id: barStatusOut; waitForEnd: true }
    onExited: {
      var found = false
      var enabled = false
      try {
        var list = JSON.parse(String(barStatusOut.text || "[]"))
        if (Array.isArray(list)) {
          for (var i = 0; i < list.length; i++) {
            if (list[i] && list[i].id === "io.github.palprateek.omafaze.bar") {
              found = true
              enabled = list[i].enabled === true
              break
            }
          }
        }
      } catch (e) {}
      root.barWidgetAvailable = found
      root.barWidgetEnabled = enabled
    }
  }

  Process {
    id: barToggleProc
    property string okText: ""
    onExited: function(exitCode) {
      if (exitCode === 0) {
        if (okText) root.say(okText, false)
      } else {
        root.say("Could not update top bar", true)
      }
      if (!barStatusProc.running) barStatusProc.running = true
    }
  }

  Process {
    id: actionProc
    property string okText: ""
    stderr: StdioCollector { id: actionErr; waitForEnd: true }
    onExited: function(exitCode) {
      // 126/127: the authorization dialog was dismissed.
      if (exitCode === 0) { if (okText) root.say(okText, false) }
      else if (exitCode === 126 || exitCode === 127) root.say("Not changed", false)
      else root.say(String(actionErr.text || "").trim().split("\n").pop() || "Failed", true)
      root.refresh()
    }
  }

  Timer {
    id: closeFallback
    interval: 3000
    onTriggered: if (root.closing) root.closed()
  }

  Process {
    id: enrollProc
    stdinEnabled: true
    stdout: SplitParser { onRead: function(line) { root.handleEnrollLine(line) } }
    onExited: function(exitCode) {
      if (root.closing) {
        closeFallback.stop()
        root.closed()
        return
      }
      if (root.enrollPhase === "auth") {
        root.enrollPhase = "error"
        root.enrollHint = exitCode === 126 || exitCode === 127 ? "Not authorized" : "Enrollment failed"
      } else if (root.enrollPhase === "running") {
        root.enrollPhase = "error"
        root.enrollHint = "Enrollment stopped"
      }
      root.refresh()
    }
  }

  Process {
    id: testProc
    command: ["@PREFIX@/bin/omafaze", "test", "--json"]
    stdout: SplitParser { onRead: function(line) { root.handleTestLine(line) } }
    onExited: function(exitCode) {
      if (root.testState === "scanning") {
        root.testState = "idle"
        testText = "Test ended"
      }
    }
  }

  PanelWindow {
    id: panel
    screen: root.targetScreen
    visible: !root.closing
    anchors { top: true; bottom: true; left: true; right: true }
    color: "transparent"
    WlrLayershell.namespace: "omafaze"
    WlrLayershell.layer: WlrLayer.Overlay
    // Hand the keyboard to the polkit dialog while it asks for a password.
    WlrLayershell.keyboardFocus: root.authPending ? WlrKeyboardFocus.None : WlrKeyboardFocus.Exclusive
    exclusionMode: ExclusionMode.Ignore

    Rectangle {
      anchors.fill: parent
      color: Commons.Color.menu.scrim
    }

    MouseArea {
      anchors.fill: parent
      onClicked: if (root.view === "main") root.dismiss()
    }

    BorderSurface {
      id: card
      width: root.cardWidth
      readonly property int desiredHeight: root.view === "main"
        ? mainHeader.implicitHeight + headerSep.implicitHeight + bodyColumn.implicitHeight + footerSep.implicitHeight + mainFooter.implicitHeight + Style.space(48) + root.pad * 2
        : (root.view === "enroll" ? enrollView.implicitHeight : testView.implicitHeight) + root.pad * 2
      height: Math.min(desiredHeight, root.maxCardHeight)
      radius: Style.cornerRadius
      anchors.centerIn: parent
      color: root.background
      borderSpec: root.borderSpec
      padding: root.pad

      Behavior on height { NumberAnimation { duration: Style.duration(160); easing.type: Easing.OutCubic } }

      MouseArea { anchors.fill: parent; onClicked: keyCatcher.forceActiveFocus() }

      Item {
        id: keyCatcher
        anchors.fill: parent
        focus: true
        Keys.onPressed: function(event) {
          if (event.key === Qt.Key_Escape) {
            root.back()
            event.accepted = true
          } else if (root.view === "main" && root.renaming === -1) {
            if (event.key === Qt.Key_Down || event.key === Qt.Key_J) {
              root.scrollBodyBy(Style.space(56))
              event.accepted = true
            } else if (event.key === Qt.Key_Up || event.key === Qt.Key_K) {
              root.scrollBodyBy(-Style.space(56))
              event.accepted = true
            } else if (event.key === Qt.Key_PageDown) {
              root.scrollBodyBy(Math.max(Style.space(120), bodyFlick.height * 0.8))
              event.accepted = true
            } else if (event.key === Qt.Key_PageUp) {
              root.scrollBodyBy(-Math.max(Style.space(120), bodyFlick.height * 0.8))
              event.accepted = true
            } else if (event.key === Qt.Key_Home) {
              bodyFlick.contentY = 0
              event.accepted = true
            } else if (event.key === Qt.Key_End) {
              bodyFlick.contentY = Math.max(0, bodyFlick.contentHeight - bodyFlick.height)
              event.accepted = true
            }
          }
        }
      }

      // ------------------------------------------------------------ main
      Item {
        id: mainView
        visible: root.view === "main"
        anchors.fill: parent
        anchors.margins: root.pad

        // Pinned header: mark, title, live status, and close control.
        Item {
          id: mainHeader
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: parent.top
          implicitHeight: Math.max(headerMark.height, headerText.implicitHeight, closeButton.height)

          FaceGlyph {
            id: headerMark
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            width: Style.space(36)
            height: width
            color: root.appearances.length > 0 ? root.accent : root.foreground
            opacity: root.appearances.length > 0 ? 1 : 0.5
          }

          Column {
            id: headerText
            anchors.left: headerMark.right
            anchors.leftMargin: Style.space(12)
            anchors.right: closeButton.left
            anchors.rightMargin: Style.space(10)
            anchors.verticalCenter: parent.verticalCenter
            spacing: Style.space(2)

            Text {
              textFormat: Text.PlainText
              text: "Omafaze"
              color: root.foreground
              font.family: root.fontFamily
              font.pixelSize: Style.font.heading
              font.bold: true
            }

            Text {
              width: parent.width
              elide: Text.ElideRight
              textFormat: Text.PlainText
              color: root.foreground
              opacity: 0.62
              font.family: root.fontFamily
              font.pixelSize: Style.font.bodySmall
              text: !root.loaded ? "Checking…"
                : root.status.installed !== true ? "Not installed"
                : root.status.lockedOut === true ? "Paused — use your password once to resume"
                : (root.appearances.length === 0 ? "Not set up"
                  : root.appearances.length === 1 ? "1 appearance" : root.appearances.length + " appearances")
                  + (root.webcam ? "  ·  webcam" : "  ·  IR camera")
                  + (root.status.service === true ? "  ·  ready" : "  ·  service stopped")
            }
          }

          Rectangle {
            id: closeButton
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            width: Style.space(28)
            height: width
            radius: Style.cornerRadius
            color: closeMouse.containsMouse ? Qt.rgba(root.foreground.r, root.foreground.g, root.foreground.b, 0.12) : "transparent"

            Text {
              anchors.centerIn: parent
              textFormat: Text.PlainText
              text: "\u00d7"
              color: root.foreground
              opacity: closeMouse.containsMouse ? 1.0 : 0.6
              font.family: root.fontFamily
              font.pixelSize: Style.font.heading
            }

            MouseArea {
              id: closeMouse
              anchors.fill: parent
              hoverEnabled: true
              cursorShape: Qt.PointingHandCursor
              onClicked: root.dismiss()
            }
          }
        }

        PanelSeparator {
          id: headerSep
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: mainHeader.bottom
          anchors.topMargin: Style.space(12)
          foreground: root.foreground
        }

        // Scrollable body pinned cleanly between header and footer hairlines.
        Flickable {
          id: bodyFlick
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.top: headerSep.bottom
          anchors.topMargin: Style.space(12)
          anchors.bottom: footerSep.top
          anchors.bottomMargin: Style.space(12)
          contentWidth: width
          contentHeight: bodyColumn.implicitHeight
          clip: true
          boundsBehavior: Flickable.StopAtBounds
          flickableDirection: Flickable.VerticalFlick
          interactive: contentHeight > height

          ScrollBar.vertical: ScrollBar {
            id: bodyScrollBar
            policy: bodyFlick.interactive ? ScrollBar.AsNeeded : ScrollBar.AlwaysOff
          }

          WheelScroll {
            flickable: bodyFlick
            stepHeight: Style.space(44)
          }

          Column {
            id: bodyColumn
            width: bodyFlick.width - (bodyFlick.interactive ? bodyScrollBar.width + Style.space(8) : 0)
            spacing: Style.space(14)

            Column {
              width: parent.width
              spacing: Style.space(10)

              PanelSectionHeader {
                width: parent.width
                text: "USE FACE UNLOCK FOR"
                foreground: root.foreground
                fontFamily: root.fontFamily
              }

              Repeater {
                model: root.visiblePlaceRows
                delegate: SettingRow {
                  required property var modelData
                  width: parent.width
                  title: modelData.label
                  detail: root.placeDetail(modelData)
                  checked: root.places[modelData.key] === true
                  busy: actionProc.running
                  interactive: root.status.installed === true && !actionProc.running
                  foreground: root.foreground
                  accent: root.accent
                  fontFamily: root.fontFamily
                  onToggled: root.run([checked ? "disable" : "enable", modelData.key],
                    modelData.label + (checked ? " off" : " on"))
                }
              }
            }

            PanelSeparator { foreground: root.foreground }

            Column {
              width: parent.width
              spacing: Style.space(10)

              PanelSectionHeader {
                width: parent.width
                text: "SECURITY"
                foreground: root.foreground
                fontFamily: root.fontFamily
              }

              SettingRow {
                width: parent.width
                title: "Require attention"
                detail: "Eyes open and on the screen, not on a phone or elsewhere"
                checked: root.status.attention !== false
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "attention", checked ? "off" : "on"],
                  "Require attention " + (checked ? "off" : "on"))
              }

              SettingRow {
                width: parent.width
                title: "Ask first"
                detail: root.webcam ? "Always on with a webcam: sudo and prompts wait for Enter or a click"
                  : "sudo and prompts wait for Enter or a click"
                checked: root.webcam || root.status.confirm !== false
                busy: actionProc.running
                interactive: !root.webcam && root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "confirm", checked ? "off" : "on"],
                  "Ask first " + (checked ? "off" : "on"))
              }

              SettingRow {
                width: parent.width
                title: "Webcam fallback"
                detail: root.webcam ? "In use: this laptop has no IR camera"
                  : "Only when no IR camera is found; checks every scan for photos and screens"
                checked: root.status.rgbFallback !== false
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "rgb_fallback", checked ? "off" : "on"],
                  "Webcam fallback " + (checked ? "off" : "on"))
              }

              SettingRow {
                visible: root.webcam
                width: parent.width
                title: "Head turns"
                detail: "Strictest: also a few random head turns on every scan"
                checked: root.status.headTurns === true
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "head_turns", checked ? "off" : "on"],
                  "Head turns " + (checked ? "off" : "on"))
              }

              SettingRow {
                visible: !root.webcam
                width: parent.width
                title: "Improve noisy cameras"
                detail: "Only for clipped/blown-out IR sensors; raises impostor similarity"
                checked: root.status.irEnhance === true
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "ir_enhance", checked ? "off" : "on"],
                  "Improve noisy cameras " + (checked ? "off" : "on"))
              }

              // Compact 2-column row: label + remaining days on left, options on right.
              Item {
                width: parent.width
                implicitHeight: Math.max(reminderText.implicitHeight, reminderGroup.implicitHeight)

                Column {
                  id: reminderText
                  anchors.left: parent.left
                  anchors.right: reminderGroup.left
                  anchors.rightMargin: Style.space(12)
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(2)

                  Text {
                    width: parent.width
                    wrapMode: Text.WordWrap
                    textFormat: Text.PlainText
                    text: "Password reminder"
                    color: root.foreground
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.body
                  }

                  Text {
                    width: parent.width
                    wrapMode: Text.WordWrap
                    textFormat: Text.PlainText
                    text: root.status.passwordEvery > 0
                      ? (root.status.passwordDue === true
                          ? "Due now — use password once"
                          : "Every " + root.status.passwordEvery + "d"
                            + (typeof root.status.passwordDaysLeft === "number" ? " (" + root.status.passwordDaysLeft + "d left)" : ""))
                      : "Scheduled prompt off"
                    color: root.foreground
                    opacity: 0.5
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                  }
                }

                ButtonGroup {
                  id: reminderGroup
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  options: [
                    { value: "0", label: "Off" },
                    { value: "3", label: "3d" },
                    { value: "7", label: "7d" },
                    { value: "14", label: "14d" },
                    { value: "30", label: "30d" }
                  ]
                  value: String(root.status.passwordEvery !== undefined ? root.status.passwordEvery : 7)
                  enabled: root.status.installed === true && !actionProc.running
                  opacity: enabled ? 1 : 0.55
                  focusable: false
                  foreground: root.foreground
                  background: root.background
                  accent: root.accent
                  fontFamily: root.fontFamily
                  fontSize: Style.font.bodySmall
                  onChanged: function(value) {
                    if (value !== String(root.status.passwordEvery !== undefined ? root.status.passwordEvery : 7))
                      root.run(["set", "password_every", value], value === "0" ? "Password reminder off" : "Password reminder every " + value + " days")
                  }
                }
              }

              SettingRow {
                visible: root.status.loginManager === "greetd" && (root.status.pinReady === true || root.status.greetdPin === true)
                width: parent.width
                title: "Login PIN fallback"
                detail: root.status.pinReady === true
                  ? "Separate PAM-backed PIN (" + (root.status.greetdPinService || "omafaze-pin") + ") on greetd"
                  : "Configure /etc/pam.d/" + (root.status.greetdPinService || "omafaze-pin") + " to activate"
                checked: root.status.greetdPin === true
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "greetd_pin", checked ? "off" : "on"],
                  "Login PIN fallback " + (checked ? "off" : "on"))
              }
            }

            PanelSeparator { foreground: root.foreground }

            Column {
              width: parent.width
              spacing: Style.space(10)

              PanelSectionHeader {
                width: parent.width
                text: "CAMERA"
                foreground: root.foreground
                fontFamily: root.fontFamily
              }

              Item {
                width: parent.width
                implicitHeight: Math.max(rotateText.implicitHeight, rotateGroup.implicitHeight)

                Column {
                  id: rotateText
                  anchors.left: parent.left
                  anchors.right: rotateGroup.left
                  anchors.rightMargin: Style.space(12)
                  anchors.verticalCenter: parent.verticalCenter
                  spacing: Style.space(2)

                  Text {
                    width: parent.width
                    wrapMode: Text.WordWrap
                    textFormat: Text.PlainText
                    text: "Rotation"
                    color: root.foreground
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.body
                  }

                  Text {
                    width: parent.width
                    wrapMode: Text.WordWrap
                    textFormat: Text.PlainText
                    text: "For sideways or upside-down cameras"
                    color: root.foreground
                    opacity: 0.5
                    font.family: root.fontFamily
                    font.pixelSize: Style.font.caption
                  }
                }

                ButtonGroup {
                  id: rotateGroup
                  anchors.right: parent.right
                  anchors.verticalCenter: parent.verticalCenter
                  options: [
                    { value: "0", label: "0°" },
                    { value: "90", label: "90°" },
                    { value: "180", label: "180°" },
                    { value: "270", label: "270°" }
                  ]
                  value: String(root.status.rotate || 0)
                  enabled: root.status.installed === true && !actionProc.running
                  opacity: enabled ? 1 : 0.55
                  focusable: false
                  foreground: root.foreground
                  background: root.background
                  accent: root.accent
                  fontFamily: root.fontFamily
                  fontSize: Style.font.bodySmall
                  onChanged: function(value) {
                    if (value !== String(root.status.rotate || 0))
                      root.run(["set", "rotate", value], value === "0" ? "Camera upright" : "Camera turned " + value + "°")
                  }
                }
              }
            }

            PanelSeparator { foreground: root.foreground }

            Column {
              width: parent.width
              spacing: Style.space(10)

              PanelSectionHeader {
                width: parent.width
                text: "MENU & UPDATES"
                foreground: root.foreground
                fontFamily: root.fontFamily
              }

              SettingRow {
                width: parent.width
                title: "Show in top bar"
                detail: root.barWidgetAvailable
                  ? "Optional quick-access icon on the bar (off by default)"
                  : "Optional bar button not installed; run omafaze update"
                checked: root.barWidgetEnabled
                busy: barToggleProc.running
                interactive: root.barWidgetAvailable && !barToggleProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.toggleBarWidget()
              }

              SettingRow {
                width: parent.width
                title: "Update notifications"
                detail: "Check releases after login and daily; notify when newer"
                checked: root.status.updateCheck !== false
                busy: actionProc.running
                interactive: root.status.installed === true && !actionProc.running
                foreground: root.foreground
                accent: root.accent
                fontFamily: root.fontFamily
                onToggled: root.run(["set", "update_check", checked ? "off" : "on"],
                  "Update notifications " + (checked ? "off" : "on"))
              }
            }

            PanelSeparator { foreground: root.foreground }

            Column {
              width: parent.width
              spacing: Style.space(10)

              PanelSectionHeader {
                width: parent.width
                text: "APPEARANCES"
                foreground: root.foreground
                fontFamily: root.fontFamily
              }

              Text {
                visible: root.loaded && root.appearances.length === 0
                textFormat: Text.PlainText
                text: "No face set up yet."
                color: root.foreground
                opacity: 0.6
                font.family: root.fontFamily
                font.pixelSize: Style.font.bodySmall
              }

              Repeater {
                model: root.appearances
                delegate: AppearanceRow {
                  required property var modelData
                  required property int index
                  width: parent.width
                  name: String(modelData.name || "")
                  created: String(modelData.created || "")
                  kind: String(modelData.kind || "ir")
                  editing: root.renaming === index
                  interactive: !actionProc.running
                  foreground: root.foreground
                  accent: root.accent
                  fontFamily: root.fontFamily
                  onRenameStarted: root.startRename(index)
                  onRenamed: function(newName) { root.finishRename(index, newName) }
                  onRenameCancelled: root.cancelRename()
                  onRemoveRequested: root.run(["remove", String(index + 1)], "Removed " + (modelData.name || "appearance"))
                }
              }

              Button {
                visible: root.status.installed === true && root.appearances.length < root.maxAppearances
                text: root.appearances.length === 0 ? "Set up Omafaze" : "Add another appearance"
                bordered: true
                foreground: root.accent
                fontFamily: root.fontFamily
                onClicked: root.startEnroll()
              }

              Text {
                visible: root.loaded && root.appearances.length >= root.maxAppearances
                width: parent.width
                wrapMode: Text.WordWrap
                textFormat: Text.PlainText
                text: "Up to " + root.maxAppearances + " appearances. Remove one to add another."
                color: root.foreground
                opacity: 0.5
                font.family: root.fontFamily
                font.pixelSize: Style.font.caption
              }
            }
          }
        }

        PanelSeparator {
          id: footerSep
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.bottom: mainFooter.top
          anchors.bottomMargin: Style.space(12)
          foreground: root.foreground
        }

        // Pinned footer: Test on the left; messages or hint on the right.
        Item {
          id: mainFooter
          anchors.left: parent.left
          anchors.right: parent.right
          anchors.bottom: parent.bottom
          implicitHeight: Math.max(testButton.implicitHeight, footerText.implicitHeight)

          Button {
            id: testButton
            anchors.left: parent.left
            anchors.verticalCenter: parent.verticalCenter
            text: "Test"
            bordered: true
            visible: root.appearances.length > 0
            foreground: root.foreground
            fontFamily: root.fontFamily
            onClicked: root.startTest()
          }

          Text {
            id: footerText
            anchors.left: testButton.visible ? testButton.right : parent.left
            anchors.leftMargin: testButton.visible ? Style.space(14) : 0
            anchors.right: parent.right
            anchors.verticalCenter: parent.verticalCenter
            horizontalAlignment: Text.AlignRight
            elide: Text.ElideLeft
            textFormat: Text.PlainText
            text: root.message || (bodyFlick.interactive ? "Scroll for more  ·  Esc to close" : "Esc to close")
            color: root.messageIsError ? root.statusError : root.foreground
            opacity: root.message ? 0.92 : 0.45
            font.family: root.fontFamily
            font.pixelSize: Style.font.caption
          }
        }
      }

      // ---------------------------------------------------------- enroll
      Column {
        id: enrollView
        visible: root.view === "enroll"
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        anchors.margins: root.pad
        spacing: Style.space(16)

        EnrollRing {
          anchors.horizontalCenter: parent.horizontalCenter
          width: Math.min(parent.width, Style.space(250))
          height: width
          filled: root.enrollFilled
          preview: root.enrollPhase === "running" ? root.enrollPreview : []
          done: root.enrollPhase === "done"
          color: root.foreground
          accent: root.accent
          fontFamily: Style.font.family
        }

        Text {
          width: parent.width
          horizontalAlignment: Text.AlignHCenter
          wrapMode: Text.WordWrap
          textFormat: Text.PlainText
          text: root.enrollHint
          color: root.enrollPhase === "error" ? root.errorColor : root.foreground
          font.family: root.fontFamily
          font.pixelSize: Style.font.body
        }

        Button {
          anchors.horizontalCenter: parent.horizontalCenter
          text: root.enrollPhase === "done" ? "Done" : (root.enrollPhase === "error" ? "Back" : "Cancel")
          bordered: true
          foreground: root.enrollPhase === "done" ? root.accent : root.foreground
          fontFamily: root.fontFamily
          onClicked: root.back()
        }
      }

      // ------------------------------------------------------------ test
      Column {
        id: testView
        visible: root.view === "test"
        anchors.left: parent.left
        anchors.right: parent.right
        anchors.verticalCenter: parent.verticalCenter
        anchors.margins: root.pad
        spacing: Style.space(16)

        FaceGlyph {
          anchors.horizontalCenter: parent.horizontalCenter
          width: Style.space(110)
          height: width
          mode: root.testState
          color: root.foreground
          successColor: root.accent
          errorColor: root.errorColor
        }

        Text {
          width: parent.width
          horizontalAlignment: Text.AlignHCenter
          wrapMode: Text.WordWrap
          textFormat: Text.PlainText
          text: root.testText
          color: root.testState === "success" ? root.statusAccent : (root.testState === "failure" ? root.statusError : root.foreground)
          font.family: root.fontFamily
          font.pixelSize: Style.font.body
        }

        Text {
          visible: root.testDetail !== ""
          width: parent.width
          horizontalAlignment: Text.AlignHCenter
          wrapMode: Text.WordWrap
          textFormat: Text.PlainText
          text: root.testDetail
          color: root.foreground
          opacity: 0.65
          font.family: Style.font.family
          font.pixelSize: Style.font.caption
        }

        Row {
          anchors.horizontalCenter: parent.horizontalCenter
          spacing: Style.space(10)
          Button {
            text: "Again"
            bordered: true
            visible: root.testState !== "scanning"
            foreground: root.foreground
            fontFamily: root.fontFamily
            onClicked: root.startTest()
          }
          Button {
            text: "Back"
            bordered: true
            foreground: root.foreground
            fontFamily: root.fontFamily
            onClicked: root.back()
          }
        }
      }
    }
  }
}
