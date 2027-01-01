// framecorder's installer for the steam frame. site/install downloads it and
// runs it: install or update, the panels' permission, or removing it.

import * as headset from "./headset"
import { Screen, type Tone } from "./screen"

const quit = { value: "quit", name: "quit", description: "" } as const
const done = { value: "done", name: "done", description: "" } as const
const skip = { value: "skip", name: "skip, unlock manually", description: "" } as const

async function main(screen: Screen): Promise<string | void> {
  if (process.platform !== "linux" || process.arch !== "arm64") {
    await screen.ask("this is for the steam frame", `this machine is ${process.platform} ${process.arch}.`, [quit], "bad")
    return
  }
  if (!headset.installed()) {
    const pick = await screen.ask(
      "install framecorder?",
      "records what the frame's panels show. about 5 MB.",
      [{ value: "install", name: "install", description: "" }, quit],
    )
    if (pick === "install") return install(screen)
    return
  }

  const pick = await screen.ask("framecorder is installed", "", [
    { value: "update", name: "update", description: "" },
    { value: "remove", name: "remove", description: "" },
    quit,
  ])
  if (pick === "update") return install(screen)
  if (pick === "remove") await remove(screen)
}

async function install(screen: Screen): Promise<string | void> {
  const unlocked = headset.unlocked()
  const auth = unlocked ? "ok" : await authorize(screen)
  if (auth === "quit") return
  await headset.install((status) => screen.busy("installing framecorder", status), auth === "skip")
  const needsUnlock = () => !headset.unlocked() || (unlocked && headset.helperOutdated())
  let pending = needsUnlock()
  let failure = ""
  if (pending && auth !== "skip" && (await authorize(screen, true)) === "ok") {
    screen.busy("installing framecorder", unlocked ? "updating the panel helper" : "unlocking the panels")
    try {
      await headset.unlock()
      pending = needsUnlock()
    } catch (e) {
      failure = e instanceof Error ? e.message : String(e)
    }
  }
  if (pending) {
    const command = headset.manualUnlock()
    const status = headset.unlocked()
      ? "the panel helper still needs updating."
      : "framecorder records steamvr's view (16:9, left eye) until you unlock the panels."
    await screen.ask(
      "framecorder is installed",
      status + "\n\nchoose done to print this command in your terminal.\n\n" + command,
      [done],
      "good",
    )
    const hint = "run this in konsole or over ssh on the frame. " +
      "if you don't have a steamos password yet, run passwd first."
    return [failure, hint, command].filter(Boolean).join("\n\n")
  }
  await screen.ask(
    "framecorder is ready",
    "open the steamvr dashboard in the headset: framecorder is a tab there.\n\nrun this again to update or remove it.",
    [done],
    "good",
  )
}

async function ensurePassword(screen: Screen): Promise<"ok" | "skip" | "quit"> {
  if (headset.hasPassword()) {
    return screen.ask(
      "unlock the panels?",
      "sudo needs your steamos password once so framecorder can read the panels.",
      [{ value: "ok", name: "enter password", description: "" }, skip, quit],
    )
  }
  let heading = "set a password to unlock the panels"
  let tone: Tone = "normal"
  do {
    const pick = await screen.ask(
      heading,
      "",
      [
        { value: "set", name: "set a password here", description: "runs passwd in this terminal" },
        { value: "check", name: "check again", description: "steam settings -> developer -> user password" },
        skip,
        quit,
      ],
      tone,
    )
    if (pick === "skip" || pick === "quit") return pick
    if (pick === "set") {
      const res = await screen.handOver(headset.setPassword)
      heading = res.said.split("\n").at(-1) || "no password was set"
    } else {
      heading = "still no password set"
    }
    tone = "bad"
  } while (!headset.hasPassword())
  return "ok"
}

async function authorize(screen: Screen, retry = false): Promise<"ok" | "skip" | "quit"> {
  if (headset.sandboxed()) {
    return screen.ask(
      "this terminal is sandboxed",
      "sudo can't run here. you can install now and unlock the panels later in konsole or over ssh.",
      [skip, quit],
    )
  }
  if (retry && (await headset.authorized())) return "ok"
  const pick = await ensurePassword(screen)
  if (pick !== "ok") return pick
  if (!retry && (await headset.authorized())) return "ok"
  for (;;) {
    const res = await screen.handOver(headset.authorize)
    if (res.ok) return "ok"
    const body = res.said ? `${res.said}\n\ntry your password again?` : "try your password again?"
    const again = await screen.ask("that didn't work", body, [
      { value: "retry", name: "try again", description: "" }, skip, quit,
    ], "bad")
    if (again !== "retry") return again
  }
}

async function remove(screen: Screen): Promise<void> {
  const pick = await screen.ask("remove framecorder?", "your videos stay in ~/Videos/framecorder.", [
    { value: "remove", name: "remove", description: "programs, settings and pairings" },
    { value: "cancel", name: "cancel", description: "" },
  ])
  if (pick !== "remove") return
  screen.busy("removing framecorder", "removing")
  await headset.remove()
  await screen.ask("framecorder is gone", "your videos are still in ~/Videos/framecorder.", [done], "good")
}

const screen = await Screen.open()
// konsole closed: there's no one left to ask, and the terminal's gone
process.on("SIGHUP", () => process.exit(129))
let instructions: string | void = undefined
try {
  instructions = await main(screen)
} catch (e) {
  await screen.ask("something went wrong", e instanceof Error ? e.message : String(e), [done], "bad")
} finally {
  screen.close()
}
if (instructions) process.stdout.write(`\n${instructions}\n\n`)
