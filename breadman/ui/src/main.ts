import { invoke } from "@tauri-apps/api/core";
import "./app.css";
import { mount } from "svelte";
import App from "./App.svelte";
import { initTheme } from "./lib/theme";

function reportFrontendError(message: string, source?: string) {
  const text = (message ?? "").slice(0, 2000);
  if (!text) return;
  void invoke("report_frontend_error", {
    message: text,
    source: source ? source.slice(0, 200) : null,
  }).catch(() => {});
}

window.addEventListener("error", (event) => {
  reportFrontendError(
    event.message || String(event.error ?? "frontend error"),
    event.filename,
  );
});
window.addEventListener("unhandledrejection", (event) => {
  reportFrontendError(
    event.reason instanceof Error ? event.reason.message : String(event.reason),
    "unhandledrejection",
  );
});

void initTheme();

const app = mount(App, { target: document.getElementById("app")! });

export default app;
