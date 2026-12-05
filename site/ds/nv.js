(() => {
  const root = document.documentElement;
  const storageKey = "nv-theme";
  const modes = ["auto", "dark", "light"];
  const labels = { auto: "Theme: auto", dark: "Theme: dark", light: "Theme: light" };

  function applyTheme(mode) {
    if (mode === "light" || mode === "dark") {
      root.setAttribute("data-theme", mode);
    } else {
      root.removeAttribute("data-theme");
    }
    const button = document.querySelector("[data-nv-theme]");
    if (button) {
      const span = button.querySelector("[data-nv-theme-mode]"); if (span) span.textContent = mode; else button.textContent = labels[mode] || labels.auto;
      button.setAttribute("aria-label", "Switch color theme (" + mode + ")");
    }
  }

  let current = "auto";
  try {
    const saved = localStorage.getItem(storageKey);
    if (saved && modes.includes(saved)) current = saved;
  } catch {}
  applyTheme(current);

  const themeBtn = document.querySelector("[data-nv-theme]");
  if (themeBtn) {
    themeBtn.addEventListener("click", () => {
      current = modes[(modes.indexOf(current) + 1) % modes.length];
      try {
        localStorage.setItem(storageKey, current);
      } catch {}
      applyTheme(current);
    });
  }

  document.querySelectorAll("[data-nv-copy]").forEach((button) => {
    const live = button.querySelector("span") || button;
    let timer = 0;
    button.addEventListener("click", async () => {
      const container = button.closest(".nv-code, .nv-cli");
      if (!container) return;
      let text = button.getAttribute("data-nv-copy-text");
      if (!text) {
        const cmds = container.querySelectorAll(".nv-cli-cmd");
        if (cmds.length > 0) {
          text = Array.from(cmds).map((el) => el.textContent).join("\n");
        } else {
          const code = container.querySelector("pre code") || container.querySelector("pre");
          text = code ? code.textContent : "";
        }
      }
      clearTimeout(timer);
      try {
        await navigator.clipboard.writeText(text);
        live.textContent = "Copied";
      } catch {
        live.textContent = "Copy failed";
      }
      timer = window.setTimeout(() => {
        live.textContent = "Copy";
      }, 1800);
    });
  });

  document.querySelectorAll("[data-nv-tabs]").forEach((group) => {
    const tabs = Array.from(group.querySelectorAll('[role="tab"]'));
    const panels = Array.from(group.querySelectorAll('[role="tabpanel"]'));
    function select(index, focus) {
      tabs.forEach((tab, i) => {
        const active = i === index;
        tab.setAttribute("aria-selected", active ? "true" : "false");
        tab.tabIndex = active ? 0 : -1;
        if (panels[i]) panels[i].hidden = !active;
      });
      if (focus && tabs[index]) tabs[index].focus();
    }
    tabs.forEach((tab, index) => {
      tab.addEventListener("click", () => select(index, false));
      tab.addEventListener("keydown", (event) => {
        if (event.key === "ArrowRight") {
          event.preventDefault();
          select((index + 1) % tabs.length, true);
        } else if (event.key === "ArrowLeft") {
          event.preventDefault();
          select((index - 1 + tabs.length) % tabs.length, true);
        } else if (event.key === "Home") {
          event.preventDefault();
          select(0, true);
        } else if (event.key === "End") {
          event.preventDefault();
          select(tabs.length - 1, true);
        }
      });
    });
  });

  document.querySelectorAll("[data-nv-diagram]").forEach((figure) => {
    const trigger = figure.querySelector("[data-nv-zoom]");
    if (!trigger) return;
    const title = figure.getAttribute("data-nv-diagram-title") || "Diagram";
    trigger.addEventListener("click", () => {
      const svg = trigger.querySelector("svg");
      if (!svg) return;
      let dialog = document.getElementById("nv-diagram-dialog");
      if (!dialog) {
        dialog = document.createElement("dialog");
        dialog.id = "nv-diagram-dialog";
        dialog.className = "nv-dialog";
        dialog.innerHTML =
          '<div class="nv-dialog-toolbar">' +
          '<button type="button" data-zoom-out>− Zoom out</button>' +
          '<button type="button" data-zoom-in>+ Zoom in</button>' +
          '<button type="button" data-zoom-reset>Reset</button>' +
          '<span class="nv-dialog-scale" data-zoom-label>100%</span>' +
          '<button type="button" class="nv-dialog-close" data-zoom-close>Close esc</button>' +
          '</div>' +
          '<div class="nv-dialog-canvas"><div class="nv-dialog-stage" data-zoom-stage></div></div>';
        document.body.appendChild(dialog);
        dialog.addEventListener("click", (event) => {
          if (event.target === dialog) dialog.close();
        });
        dialog.querySelector("[data-zoom-close]").addEventListener("click", () => dialog.close());
      }
      dialog.setAttribute("aria-label", title);
      const stage = dialog.querySelector("[data-zoom-stage]");
      const label = dialog.querySelector("[data-zoom-label]");
      stage.innerHTML = "";
      const clone = svg.cloneNode(true);
      clone.style.width = "min(960px, 85vw)";
      stage.appendChild(clone);
      let scale = 1;
      function update(next) {
        scale = Math.min(4, Math.max(0.5, next));
        stage.style.transform = "scale(" + scale + ")";
        label.textContent = Math.round(scale * 100) + "%";
      }
      update(1);
      dialog.querySelector("[data-zoom-out]").onclick = () => update(scale / 1.25);
      dialog.querySelector("[data-zoom-in]").onclick = () => update(scale * 1.25);
      dialog.querySelector("[data-zoom-reset]").onclick = () => update(1);
      dialog.showModal();
    });
  });
})();
