import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.Greetd

// The login screen. greetd runs it as the greeter user under Hyprland
// (/usr/share/omafaze/greetd/greeter) on the boot splash's own window: the
// logo and the password field, for the one user greetd's configuration names
// (omarchy-system-login writes it). greetd checks the password through PAM and
// starts that user's session.
//
// Omafaze scans a face once, by itself, after the screen settles. The PAM
// helper runs first in the stack and asks through greetd for the password:
// an empty answer is the face request, and the camera looks. A typed answer
// skips the camera and goes straight to PAM's password check. If the scan
// misses, the attempt ends and this screen shows the field again, so a face
// failure never locks anyone out.
ShellRoot {
  id: root

  readonly property string user: Quickshell.env("OMARCHY_GREETER_USER") ?? ""
  // default/splash/login-session, which autologin starts too.
  readonly property var session: ["/usr/share/omarchy/default/splash/login-session"]

  // password: the field. scan: the camera is looking for a face while the
  // field stays usable for a typed fallback. progress: PAM is checking a
  // password or starting the session.
  property string phase: "password"
  readonly property Password password: Password {
    editable: root.phase === "password" || root.phase === "scan"
  }
  property real progress: 0
  // The answer held for the helper's prompt: an empty string asks for a face
  // scan, anything else skips the camera for PAM's password check.
  property string pending: ""
  property bool responseReady: false
  // True from createSession until greetd launches the session or refuses it.
  property bool sessionOpen: false
  // Only one automatic scan per screen. Enter on the empty field retries.
  property bool autoTried: false
  property string message: ""

  // The layouts default/splash/greeter exported, which Hyprland switches
  // between on a click or Shift+Tab (Splash.qml).
  readonly property Layouts layouts: Layouts {
    layout: Quickshell.env("OMARCHY_SPLASH_XKBLAYOUT") ?? ""
    variant: Quickshell.env("OMARCHY_SPLASH_XKBVARIANT") ?? ""
    onIndexChanged: {
      switchLayout.command = ["hyprctl", "switchxkblayout", "all", String(index)]
      switchLayout.running = true
    }
  }

  // switchxkblayout is a hyprctl command rather than a dispatcher. A click
  // while one runs has the latest start once it ends, so they land in order.
  Process {
    id: switchLayout
  }

  readonly property var colors: theme.colors

  // There is no console to fall back to here, as there is at boot.
  function dismiss() {
    password.clear()
    if (root.sessionOpen) {
      Greetd.cancelSession()
      root.reset("")
    }
  }

  function reset(text) {
    fakeProgress.stop()
    progress = 0
    pending = ""
    responseReady = false
    sessionOpen = false
    phase = "password"
    message = text
  }

  // An empty answer to the helper's prompt is the face request: the helper
  // sees no typed password and looks through the camera.
  function startFace() {
    if (root.phase !== "password" || root.sessionOpen) return
    password.clear()
    password.failed = false
    pending = ""
    responseReady = true
    sessionOpen = true
    phase = "scan"
    message = "Look at the camera, or type your password"
    fakeProgress.restart()
    Greetd.createSession(user)
  }

  function submit() {
    if (phase === "scan") {
      // A password typed while the camera scans cannot interrupt it. Hold it
      // for a fresh attempt if the scan misses (see onAuthFailure).
      const typed = password.take()
      if (typed !== "") {
        pending = typed
        responseReady = true
        message = "Signing in…"
      }
      return
    }
    if (phase !== "password" || sessionOpen) return
    const typed = password.take()
    autoTried = true
    sessionOpen = true
    pending = typed
    responseReady = true
    phase = typed === "" ? "scan" : "progress"
    message = typed === "" ? "Look at the camera, or type your password" : ""
    fakeProgress.restart()
    Greetd.createSession(user)
  }

  // Hyprland hides its pointer (greeter.lua) until it has moved with the field
  // up (Splash.qml); then it shows until it rests 3 seconds or a key is typed.
  function showPointer() {
    pointerOn.running = true
  }

  Process {
    id: pointerOn
    command: ["hyprctl", "eval", "hl.config({ cursor = { invisible = false } })"]
  }

  // One automatic scan, after the screen has settled. Typing stops it from
  // starting; Enter on the empty field retries it afterwards.
  Timer {
    interval: 1200
    repeat: false
    running: root.phase === "password" && !root.sessionOpen && !root.autoTried
    onTriggered: {
      root.autoTried = true
      if (root.password.text === "") root.startFace()
    }
  }

  Connections {
    target: Greetd

    function onAuthMessage(message, error, responseRequired, echoResponse) {
      if (!responseRequired) return
      if (root.responseReady) {
        const answer = root.pending
        root.pending = ""
        root.responseReady = false
        Greetd.respond(answer)
        return
      }
      // A prompt with nothing queued (a password change for an expired one,
      // say) has no answer here, as at the stock screen.
      Greetd.cancelSession()
      root.password.failed = true
      root.reset("Login failed — use your password")
      root.autoTried = true
    }

    function onReadyToLaunch() {
      root.pending = ""
      root.responseReady = false
      root.message = "Signing in…"
      Greetd.launch(root.session, [], true)
    }

    function onAuthFailure(message) {
      root.autoTried = true
      if (root.responseReady && root.pending !== "") {
        // A password typed during the scan missed with it; sign in with it
        // in a fresh attempt instead of making the user type again.
        root.password.failed = true
        root.sessionOpen = true
        root.phase = "progress"
        root.message = "Signing in…"
        fakeProgress.restart()
        Greetd.createSession(user)
        return
      }
      root.password.failed = true
      root.reset("Password not accepted — try again")
    }

    function onError(error) {
      console.warn("greetd:", error)
      root.password.failed = true
      root.reset("Login failed — use your password")
      root.autoTried = true
    }
  }

  // The scanner publishes its state for the login lane here. The file is
  // root-owned and world-readable; the greeter only uses it for the line
  // under the field, never for an authentication decision.
  FileView {
    id: statusFile
    path: "/run/omafaze/status"
    watchChanges: true
    printErrors: false
    onFileChanged: reload()
    onLoaded: root.readStatus()
  }

  function readStatus() {
    if (phase !== "scan" && phase !== "progress") return
    let value
    try {
      value = JSON.parse(statusFile.text())
    } catch (error) {
      return
    }
    if (!value || value.service !== "login") return
    switch (value.state) {
      case "scanning": message = "Look at the camera…"; break
      case "turn-left": message = "Turn your head to the left…"; break
      case "turn-right": message = "Turn your head to the right…"; break
      case "turn-back": message = "Now face the camera again…"; break
      case "attention": message = "Open your eyes and look at the screen…"; break
      case "covered": message = "Uncover the camera…"; break
      case "ok": message = "Signed in"; break
      case "fail": message = "Face not recognized — use your password"; break
      case "timeout": message = "No face found — use your password"; break
      case "locked-out": message = "Too many attempts — use your password"; break
      case "no-template": message = "No face enrolled yet — use your password"; break
      case "busy": message = "The camera is finishing another attempt…"; break
      case "unavailable":
      case "disabled":
      case "error": message = "Use your password"; break
    }
  }

  SplashColors {
    id: theme
    path: "/var/lib/omarchy/login/colors"
  }

  NumberAnimation {
    id: fakeProgress
    target: root
    property: "progress"
    from: 0
    to: 0.7
    duration: 15000
    easing.type: Easing.OutQuad
  }

  Variants {
    model: Quickshell.screens

    Splash {
      required property var modelData
      screen: modelData
      shell: root
    }
  }
}
