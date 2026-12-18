import { Plugin } from "@opencode/plugin/tui";
import { renameSync, writeFileSync } from "node:fs";

export default Plugin.define({
  id: "corral.model",
  setup(context) {
    const id = process.env.CORRAL_OPENCODE_SESSION_ID;
    const path = process.env.CORRAL_OPENCODE_SELECTION;
    if (!id || !path) return;
    let last = "";
    let heartbeat = 0;
    let leftHome = false;
    const publish = () => {
      try {
        const route = context.ui.router.current();
        if (route.type === "session") leftHome = true;
        const matches = route.type === "session" ? route.sessionID === id :
          route.type === "home" && !leftHome;
        const selection = matches ? context.ui.model.current() : undefined;
        const record = JSON.stringify({ id, pid: process.pid, selection });
        if (record === last && Date.now() < heartbeat) return;
        const tmp = path + "." + process.pid + ".tmp";
        writeFileSync(tmp, record, { mode: 0o600 });
        renameSync(tmp, path);
        last = record;
        heartbeat = Date.now() + 10000;
      } catch { /* Optional metadata must never interrupt the terminal. */ }
    };
    publish();
    const timer = setInterval(publish, 1000);
    return () => clearInterval(timer);
  },
});
