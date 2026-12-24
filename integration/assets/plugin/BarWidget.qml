import QtQuick
import Quickshell.Io
import qs.Commons
import qs.Commons as Commons
import qs.Ui

// Optional Omarchy bar mark for Omafaze. Left click toggles the settings
// window. Reads status once at load (no idle timers or background polling);
// dims until at least one appearance is enrolled.
Item {
  id: root

  property bool enrolled: false
  implicitWidth: Style.space(26)
  implicitHeight: Style.space(26)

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
      } catch (e) {
        root.enrolled = false
      }
    }
  }

  Process {
    id: toggleProc
    command: ["omarchy-shell", "omafaze", "settings"]
    onExited: root.refresh()
  }

  FaceGlyph {
    anchors.centerIn: parent
    width: Math.round(parent.width * 0.72)
    height: width
    mode: "idle"
    color: Commons.Color.bar.text
    opacity: root.enrolled ? (mouse.containsMouse ? 1.0 : 0.85) : (mouse.containsMouse ? 0.65 : 0.4)
    Behavior on opacity { NumberAnimation { duration: 140 } }
  }

  MouseArea {
    id: mouse
    anchors.fill: parent
    hoverEnabled: true
    cursorShape: Qt.PointingHandCursor
    onClicked: if (!toggleProc.running) toggleProc.running = true
  }
}
