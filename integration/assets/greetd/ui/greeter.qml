import QtQuick
import Quickshell
import Quickshell.Io
import Quickshell.Services.Greetd

// The login screen. greetd runs it as the greeter user under Hyprland
// (/usr/share/omafaze/greetd/greeter) on the boot splash's own window.
//
// Upgrades (inspired by omaFace PR #26 + issue #28):
// - Runs a private SO_PEERCRED-verified Unix socket bridge (`omafaze _greeter-sock`)
//   so typing while the camera scans cancels the active scan immediately and
//   drops straight into pam_unix without waiting for camera timeout.
// - Uses a 150 ms cancelRestartTimer between Greetd.cancelSession() and
//   Greetd.createSession() to avoid the Quickshell 2b4501a reply race.
// - Supports an optional, separate PAM-backed PIN fallback (`greetd_pin=on`
//   and `/etc/pam.d/<greetd_pin_service>` present); selecting PIN cancels any
//   active face scan and focuses the PIN field. Never reads lock-screen PIN files.
ShellRoot {
  id: root

  readonly property string user: Quickshell.env("OMARCHY_GREETER_USER") ?? ""
  readonly property var session: ["/usr/share/omarchy/default/splash/login-session"]

  // password | scan | pin | progress
  property string phase: "password"
  readonly property Password password: Password {
    editable: root.phase === "password" || root.phase === "scan" || root.phase === "pin"
  }
  property real progress: 0
  property string pending: ""
  property bool responseReady: false
  property bool sessionOpen: false
  property bool autoTried: false
  property bool pinAvailable: false
  property bool attemptedPassword: false
  property string lastFaceMessage: ""
  property string faceReadyReason: ""
  property string faceUnavailableMessage: ""
  property bool pendingStartOnReady: false
  property string message: ""

  Component.onCompleted: {
    if (user !== "") sendSock("READY " + user)
  }

  readonly property Layouts layouts: Layouts {
    layout: Quickshell.env("OMARCHY_SPLASH_XKBLAYOUT") ?? ""
    variant: Quickshell.env("OMARCHY_SPLASH_XKBVARIANT") ?? ""
    onIndexChanged: {
      switchLayout.command = ["hyprctl", "switchxkblayout", "all", String(index)]
      switchLayout.running = true
    }
  }

  Process { id: switchLayout }

  // Private greeter socket bridge (instant CANCEL on first keypress).
  Process {
    id: greeterSock
    command: ["/usr/bin/omafaze", "_greeter-sock"]
    stdinEnabled: true
    running: true
    stdout: SplitParser {
      onRead: function(line) { root.handleSocketLine(line) }
    }
  }

  // Check if the opt-in PAM-backed PIN fallback is configured (issue #28).
  Process {
    id: pinCheck
    command: ["/usr/bin/omafaze", "pin-ready"]
    running: true
    onExited: function(code) { root.pinAvailable = (code === 0) }
  }

  // Quickshell 0.3.2 (2b4501a) drops cancel_session replies asynchronously;
  // wait 150 ms before opening a replacement session after cancelSession().
  Timer {
    id: cancelRestartTimer
    interval: 150
    repeat: false
    onTriggered: {
      if (root.phase === "password" && !root.sessionOpen) root.startFaceNow()
    }
  }

  readonly property var colors: theme.colors

  function sendSock(cmd) {
    if (greeterSock.running) greeterSock.write(cmd + "\n")
  }

  function unavailableMessageFor(reason) {
    switch (reason) {
      case "password-due": return "Password reminder due — type your password"
      case "locked-out": return "Too many attempts — use your password"
      case "not-enrolled": return "No face enrolled yet — use your password"
      default: return "Use your password"
    }
  }

  function handleSocketLine(line) {
    const t = String(line || "").trim()
    if (t.startsWith("READY ")) {
      const parts = t.slice(6).split(/\s+/)
      if (parts[0] === "ok") {
        faceReadyReason = "ok"
        faceUnavailableMessage = ""
        if (pendingStartOnReady) {
          pendingStartOnReady = false
          startFaceNow()
        }
      } else if (parts[0] === "no") {
        faceReadyReason = "no"
        faceUnavailableMessage = unavailableMessageFor(parts[1] || "")
        pendingStartOnReady = false
        if (phase === "password" && !sessionOpen) {
          message = faceUnavailableMessage
        }
      } else {
        faceReadyReason = ""
        if (pendingStartOnReady) {
          pendingStartOnReady = false
          startFaceNow()
        }
      }
    } else if (t.startsWith("STATUS ")) {
      const state = t.slice(7).split(/\s+/)[0]
      applyStatus(state)
    } else if (t.startsWith("RESULT ")) {
      const parts = t.slice(7).split(/\s+/)
      if (parts[0] === "unavailable" && parts[1] === "password-due") {
        lastFaceMessage = "Password reminder due — type your password"
        message = lastFaceMessage
      } else {
        applyStatus(parts[0])
      }
    }
  }

  function applyStatus(state) {
    if (phase !== "scan" && phase !== "progress") return
    switch (state) {
      case "scanning": message = "Look at the camera…"; break
      case "turn-left": message = "Turn your head to the left…"; break
      case "turn-right": message = "Turn your head to the right…"; break
      case "turn-back": message = "Now face the camera again…"; break
      case "attention": message = "Open your eyes and look at the screen…"; break
      case "covered": message = "Uncover the camera…"; break
      case "ok": message = "Signed in"; break
      case "fail":
        lastFaceMessage = "Face not recognized — use your password"
        message = lastFaceMessage
        break
      case "timeout":
        lastFaceMessage = "No face found — use your password"
        message = lastFaceMessage
        break
      case "locked-out":
        lastFaceMessage = "Too many attempts — use your password"
        message = lastFaceMessage
        break
      case "no-template":
        lastFaceMessage = "No face enrolled yet — use your password"
        message = lastFaceMessage
        break
      case "busy":
        lastFaceMessage = "The camera is finishing another attempt…"
        message = lastFaceMessage
        break
      case "unavailable":
      case "disabled":
      case "error":
        lastFaceMessage = "Use your password"
        message = lastFaceMessage
        break
    }
  }

  function dismiss() {
    password.clear()
    sendSock("CANCEL")
    if (root.sessionOpen) {
      Greetd.cancelSession()
      root.reset("")
    }
  }

  function reset(text) {
    fakeProgress.stop()
    progress = 0
    pending = ""
    attemptedPassword = false
    lastFaceMessage = ""
    responseReady = false
    sessionOpen = false
    phase = "password"
    message = text
  }

  function togglePin() {
    if (!pinAvailable) return
    if (phase === "pin") {
      password.clear()
      phase = "password"
      message = ""
      return
    }
    sendSock("CANCEL")
    password.clear()
    password.failed = false
    if (sessionOpen) {
      Greetd.cancelSession()
      sessionOpen = false
    }
    pending = ""
    responseReady = false
    autoTried = true
    phase = "pin"
    message = "Enter your login PIN"
  }

  function startFace() {
    if (root.sessionOpen) {
      sendSock("CANCEL")
      Greetd.cancelSession()
      root.reset("Look at the camera…")
      cancelRestartTimer.restart()
      return
    }
    if (root.faceReadyReason === "no") {
      root.pendingStartOnReady = true
      root.sendSock("READY " + root.user)
      return
    }
    startFaceNow()
  }

  function startFaceNow() {
    if (root.phase !== "password" || root.sessionOpen) return
    password.clear()
    password.failed = false
    pending = ""
    attemptedPassword = false
    lastFaceMessage = ""
    responseReady = true
    sessionOpen = true
    phase = "scan"
    message = "Look at the camera, or type your password"
    sendSock("FACE")
    fakeProgress.restart()
    Greetd.createSession(user)
  }

  function submit() {
    if (phase === "scan") {
      // Cancel the active face scan immediately over the greeter socket so
      // PAM drops straight to pam_unix with the typed password.
      const typed = password.take()
      if (typed !== "") {
        sendSock("CANCEL")
        attemptedPassword = true
        pending = typed
        responseReady = true
        phase = "progress"
        message = "Signing in…"
      }
      return
    }
    if (phase === "pin") {
      const pin = password.take()
      if (pin === "") return
      autoTried = true
      attemptedPassword = true
      sessionOpen = true
      pending = pin
      responseReady = true
      phase = "progress"
      message = "Checking PIN…"
      fakeProgress.restart()
      Greetd.createSession(user)
      return
    }
    if (phase === "password" && sessionOpen) {
      const typed = password.take()
      if (typed !== "") {
        attemptedPassword = true
        pending = typed
        responseReady = true
        phase = "progress"
        message = "Signing in…"
      }
      return
    }
    if (phase !== "password" || sessionOpen) return
    const typed = password.take()
    if (typed === "" && faceReadyReason === "no") {
      pendingStartOnReady = true
      sendSock("READY " + user)
      return
    }
    autoTried = true
    attemptedPassword = typed !== ""
    lastFaceMessage = ""
    sessionOpen = true
    pending = typed
    responseReady = true
    phase = typed === "" ? "scan" : "progress"
    message = typed === "" ? "Look at the camera, or type your password" : ""
    sendSock(typed === "" ? "FACE" : "CANCEL")
    fakeProgress.restart()
    Greetd.createSession(user)
  }

  function showPointer() {
    pointerOn.running = true
  }

  Process {
    id: pointerOn
    command: ["hyprctl", "eval", "hl.config({ cursor = { invisible = false } })"]
  }

  Timer {
    interval: 1200
    repeat: false
    running: root.phase === "password" && !root.sessionOpen && !root.autoTried
    onTriggered: {
      root.autoTried = true
      if (root.password.text !== "") return
      if (root.faceReadyReason === "no") {
        root.message = root.faceUnavailableMessage
        return
      }
      root.startFaceNow()
    }
  }

  // Typing any character during a face scan cancels the scan immediately.
  Connections {
    target: root.password
    function onTextChanged() {
      if (root.phase === "scan" && root.password.text.length > 0) {
        root.sendSock("CANCEL")
        root.phase = "password"
        root.message = ""
      }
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
      Greetd.cancelSession()
      root.password.failed = true
      root.reset("Login failed — use your password")
      root.autoTried = true
    }

    function onReadyToLaunch() {
      root.pending = ""
      root.responseReady = false
      root.message = "Signing in…"
      root.sendSock("QUIT")
      Greetd.launch(root.session, [], true)
    }

    function onAuthFailure(message) {
      root.autoTried = true
      if (root.responseReady && root.pending !== "") {
        root.password.failed = false
        root.attemptedPassword = true
        root.sessionOpen = true
        root.phase = "progress"
        root.message = "Signing in…"
        fakeProgress.restart()
        Greetd.createSession(user)
        return
      }
      if (!root.attemptedPassword) {
        const hadScan = root.phase === "scan" || root.phase === "progress"
        const fallback = root.lastFaceMessage !== "" ? root.lastFaceMessage : "Use your password"
        root.reset(hadScan ? fallback : root.message)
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
    if (value.state === "password") {
      lastFaceMessage = "Password reminder due — type your password"
      message = lastFaceMessage
      return
    }
    applyStatus(value.state)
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
