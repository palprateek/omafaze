import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Optional Omarchy bar widget for Omafaze (disabled by default; add it from
// Omafaze Settings -> Show in top bar, Omarchy's bar editor, or
// `omarchy bar put io.github.palprateek.omafaze.bar`).
BarWidget {
  id: root
  moduleName: "io.github.palprateek.omafaze.bar"

  property bool enrolled: false
  property bool lockedOut: false

  implicitWidth: button.implicitWidth
  implicitHeight: button.implicitHeight

  function refresh() {
    if (!statusProc.running) statusProc.running = true
  }

  Component.onCompleted: refresh()

  Process {
    id: statusProc
    command: ["@PREFIX@/bin/omafaze", "status", "--json"]
    stdout: StdioCollector { id: statusOut; waitForEnd: true }
    onExited: {
      try {
        var st = JSON.parse(String(statusOut.text || "{}"))
        root.enrolled = Array.isArray(st.appearances) && st.appearances.length > 0
        root.lockedOut = st.lockedOut === true
      } catch (e) {
        root.enrolled = false
        root.lockedOut = false
      }
    }
  }

  Process {
    id: toggleProc
    command: ["omarchy-shell", "omafaze", "settings"]
    onExited: root.refresh()
  }

  WidgetButton {
    id: button
    anchors.fill: parent
    bar: root.bar
    fixedWidth: root.vertical ? root.barSize : Math.round(root.barSize * 1.1)
    fixedHeight: root.vertical ? Math.round(root.barSize * 1.1) : root.barSize
    hasVisualContent: true
    labelVisible: false
    active: root.lockedOut
    tooltipText: root.lockedOut ? "Omafaze paused — click for settings"
      : (root.enrolled ? "Omafaze — click for settings" : "Omafaze (not set up) — click to configure")
    onPressed: function(mouseButton) {
      if (mouseButton === Qt.LeftButton && !toggleProc.running) toggleProc.running = true
    }

    FaceGlyph {
      anchors.centerIn: parent
      width: Math.round(Math.min(button.width, button.height) * 0.62)
      height: width
      mode: root.lockedOut ? "failure" : "idle"
      color: root.lockedOut ? button.activeColor : Commons.Color.bar.text
      opacity: root.enrolled || root.lockedOut ? 0.9 : 0.45
      Behavior on opacity { NumberAnimation { duration: Style.duration(140); easing.type: Easing.OutCubic } }
    }
  }
}
