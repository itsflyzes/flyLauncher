(() => {
  "use strict";

  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const state = {
    config: null,
    defaultGameDir: "",
    systemRamMb: 8192,
    session: null,
    authMode: "elyby",
    busy: false,
    msPolling: false,
    msUserCode: "",
    msVerifyUri: "https://www.microsoft.com/link",
    settingsJavaMode: "auto",
    theme: "dark",
    snowEnabled: true,
    gameRunning: false,

    // Stage 2: Versions & launch state
    allVersions: [],
    filteredVersions: [],
    isOnline: true,
    regularLoader: "Vanilla",
    selectedKey: "",
    selectedEntry: null,
    lastLaunchCtx: null,
    wasDownloading: false,
    hideProgressTimer: null,
    confirmCallback: null,
    currentCrash: null,
    playButtonProgressMode: false,
    playButtonProgressPrefix: "Installing",
  };

  // ------------------------------------------------------------------
  // Stage 3: Mods & Modpacks State & Logic
  // ------------------------------------------------------------------
  const modsState = {
    subtab: "browse",
    page: 0,
    pageSize: 15,
    totalHits: 0,
    projects: [],
    installingId: "",
    installProgress: 0,
    installedMods: [],
    installedModpacks: [],
  };

  function bindModsEvents() {
    document.querySelectorAll(".mods-subtab").forEach((btn) => {
      btn.addEventListener("click", () => switchModsSubtab(btn.dataset.subtab));
    });

    $("btn-mods-search").addEventListener("click", () => {
      modsState.page = 0;
      searchModsCatalog();
    });

    $("mods-search-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        modsState.page = 0;
        searchModsCatalog();
      }
    });

    $("mods-type-select").addEventListener("change", () => {
      modsState.page = 0;
      searchModsCatalog();
    });

    $("mods-source-select").addEventListener("change", () => {
      modsState.page = 0;
      searchModsCatalog();
    });

    $("btn-mods-prev").addEventListener("click", () => {
      if (modsState.page > 0) {
        modsState.page -= 1;
        searchModsCatalog();
      }
    });

    $("btn-mods-next").addEventListener("click", () => {
      if ((modsState.page + 1) * modsState.pageSize < modsState.totalHits) {
        modsState.page += 1;
        searchModsCatalog();
      }
    });

    $("btn-mods-refresh-installed").addEventListener("click", () => {
      refreshInstalledMods();
    });
  }

  function updateModsTargetBadge() {
    const badge = $("mods-target-badge");
    if (!badge) return;
    if (modsState.subtab === "ai") {
      if (aiState.blueprint) {
        const lv = aiState.blueprint.loader_version ? ` ${aiState.blueprint.loader_version}` : "";
        badge.textContent = `AI Target: ${aiState.blueprint.mc_version} • ${aiState.blueprint.loader}${lv}`;
      } else {
        const mc = ($("ai-mc-select") && $("ai-mc-select").value) || "1.21.1";
        const ldr = ($("ai-loader-select") && $("ai-loader-select").value) || "NeoForge";
        badge.textContent = `AI Target: ${mc} • ${ldr}`;
      }
      return;
    }
    const sel = getActiveSelection();
    if (!sel || !sel.mcVersion) {
      badge.textContent = "Target: No version selected";
      return;
    }
    const prefix = sel.isModpack && state.selectedEntry ? `[Pack] ${state.selectedEntry.modpack_name} • ` : "";
    badge.textContent = `Target: ${prefix}${sel.mcVersion} • ${sel.loader}`;
  }

  function switchModsSubtab(subtab) {
    modsState.subtab = subtab;
    document.querySelectorAll(".mods-subtab").forEach((b) => {
      b.classList.toggle("active", b.dataset.subtab === subtab);
    });
    $("mods-view-browse").classList.toggle("hidden", subtab !== "browse");
    $("mods-view-installed").classList.toggle("hidden", subtab !== "installed");
    $("mods-view-ai").classList.toggle("hidden", subtab !== "ai");

    updateModsTargetBadge();
    if (subtab === "installed") {
      refreshInstalledMods();
    } else if (subtab === "ai") {
      syncAiSelectorsFromPlay();
      updateModsTargetBadge();
    } else if (modsState.projects.length === 0) {
      searchModsCatalog();
    }
  }

  function setModsStatus(text, kind = "") {
    const el = $("mods-browse-status");
    el.textContent = text || "";
    el.className = "mods-status-line" + (kind ? ` ${kind}` : "");
  }

  function formatDownloads(n) {
    const num = Number(n || 0);
    if (num >= 1_000_000) return `${(num / 1_000_000).toFixed(1)}M`;
    if (num >= 1_000) return `${Math.round(num / 1_000)}K`;
    return String(num);
  }

  function formatBytes(bytes) {
    const b = Number(bytes || 0);
    if (b >= 1024 * 1024) return `${(b / (1024 * 1024)).toFixed(1)} MB`;
    if (b >= 1024) return `${Math.round(b / 1024)} KB`;
    return `${b} B`;
  }

  function escapeHtml(str) {
    return String(str || "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  async function searchModsCatalog() {
    const sel = getActiveSelection();
    const mcVersion = sel ? sel.mcVersion : "";
    const loader = sel ? sel.loader : state.regularLoader || "Vanilla";
    const projectType = $("mods-type-select").value || "mod";
    const source = $("mods-source-select").value || "modrinth";
    const query = $("mods-search-input").value.trim();

    if ((projectType === "mod" || projectType === "modpack") && loader === "Vanilla" && !query) {
      setModsStatus("Tip: Select Fabric, Quilt, Forge, or NeoForge on the Play tab for loader-specific mods.", "");
    } else {
      setModsStatus(`Searching ${source === "curseforge" ? "CurseForge" : "Modrinth"}...`, "");
    }

    $("btn-mods-search").disabled = true;
    $("btn-mods-prev").disabled = true;
    $("btn-mods-next").disabled = true;

    try {
      const res = await invoke("search_mods_cmd", {
        query,
        projectType,
        mcVersion,
        loader,
        source,
        offset: modsState.page * modsState.pageSize,
        limit: modsState.pageSize,
      });

      modsState.projects = res.projects || [];
      modsState.totalHits = Number(res.total_hits || 0);
      renderModSearchResults(true);

      const totalPages = Math.max(1, Math.ceil(modsState.totalHits / modsState.pageSize));
      $("mods-page-info").textContent = `Page ${modsState.page + 1} of ${totalPages}`;
      $("btn-mods-prev").disabled = modsState.page <= 0;
      $("btn-mods-next").disabled = (modsState.page + 1) * modsState.pageSize >= modsState.totalHits;

      if (modsState.projects.length > 0 && !$("mods-browse-status").textContent.startsWith("Tip:")) {
        setModsStatus(`Found ${modsState.totalHits} results (${mcVersion || "any"} • ${loader})`, "");
      }
    } catch (err) {
      modsState.projects = [];
      renderModSearchResults();
      setModsStatus(String(err), "err");
    } finally {
      $("btn-mods-search").disabled = false;
    }
  }

  function updateInstallButtonProgress(ratio) {
    const pct = Math.round(Math.max(0, Math.min(1, Number(ratio || 0))) * 100);
    modsState.installProgress = ratio;
    const activeBtn = document.querySelector(".btn-install-proj.btn-progress-active");
    if (activeBtn) {
      const fill = activeBtn.querySelector(".btn-progress-fill");
      const label = activeBtn.querySelector(".btn-progress-label");
      if (fill) fill.style.width = `${pct}%`;
      if (label) label.textContent = pct > 0 ? `Installing ${pct}%` : "Installing...";
    }
  }

  function renderModSearchResults(resetScroll = false) {
    const list = $("mods-results-list");
    const prevScroll = list.scrollTop;
    list.innerHTML = "";

    if (!modsState.projects.length) {
      list.innerHTML = `<div class="mods-empty-msg">No matching projects found for the current filters.</div>`;
      return;
    }

    const pct = Math.round(Math.max(0, Math.min(1, modsState.installProgress || 0)) * 100);

    for (const proj of modsState.projects) {
      const card = document.createElement("div");
      card.className = "mod-item-card";

      const initial = escapeHtml((proj.title || "?").charAt(0).toUpperCase());
      const safeIcon = proj.icon_url && /^https?:\/\//i.test(proj.icon_url) ? escapeHtml(proj.icon_url) : "";
      const iconHtml = safeIcon
        ? `<img src="${safeIcon}" alt="" loading="lazy" onerror="this.remove()" />`
        : initial;

      const isInstallingThis = modsState.installingId === proj.id;
      const btnDisabled = state.busy || Boolean(modsState.installingId);

      const btnClass = isInstallingThis
        ? "btn btn-sm btn-install-proj btn-progress-active"
        : "btn btn-primary btn-sm btn-install-proj";
      const btnContent = isInstallingThis
        ? `<span class="btn-progress-fill" style="width: ${pct}%"></span><span class="btn-progress-label">${pct > 0 ? `Installing ${pct}%` : "Installing..."}</span>`
        : "Install";

      card.innerHTML = `
        <div class="mod-item-left">
          <div class="mod-icon">${iconHtml}</div>
          <div class="mod-item-meta">
            <div class="mod-item-title-row">
              <span class="mod-item-title">${escapeHtml(proj.title)}</span>
              <span class="mod-item-sub">by ${escapeHtml(proj.author)} • ${formatDownloads(proj.downloads)}</span>
            </div>
            <div class="mod-item-desc">${escapeHtml(proj.description)}</div>
          </div>
        </div>
        <div class="mod-item-actions">
          <button class="${btnClass}" type="button" ${btnDisabled ? "disabled" : ""}>
            ${btnContent}
          </button>
        </div>
      `;

      card.querySelector(".btn-install-proj").addEventListener("click", () => {
        handleInstallProject(proj);
      });

      list.appendChild(card);
    }

    list.scrollTop = resetScroll ? 0 : prevScroll;
  }

  async function handleInstallProject(proj) {
    if (state.busy || modsState.installingId) return;
    const sel = getActiveSelection();
    const mcVersion = sel ? sel.mcVersion : "";
    const loader = sel ? sel.loader : state.regularLoader || "Vanilla";
    const modpackKey = sel ? sel.modpackKey : "";

    modsState.installingId = proj.id;
    modsState.installProgress = 0.04;
    state.busy = true;
    state.wasDownloading = true;
    syncPlayControlsDisabled();
    renderModSearchResults(false);
    showProgress();
    setProgress(`Installing ${proj.title}...`, 0.04, "");
    setModsStatus(`Installing ${proj.title}...`, "");

    try {
      const res = await invoke("install_mod_cmd", {
        source: proj.source || "modrinth",
        projectId: proj.id,
        title: proj.title,
        projectType: proj.project_type || "mod",
        mcVersion,
        loader,
        modpackKey,
      });

      modsState.installingId = "";
      modsState.installProgress = 0;
      state.busy = false;
      state.wasDownloading = false;
      syncPlayControlsDisabled();
      renderModSearchResults(false);
      setProgress(`Installed ${res.title}`, 1.0, "");
      scheduleHideProgress(1400);
      setModsStatus(
        `Installed ${res.title} (${(res.installed_files || []).join(", ")})`,
        "ok"
      );

      if (res.modpack_key) {
        await refreshVersions(true);
      }
      if (modsState.subtab === "installed") {
        await refreshInstalledMods();
      }
    } catch (err) {
      modsState.installingId = "";
      modsState.installProgress = 0;
      state.busy = false;
      state.wasDownloading = false;
      syncPlayControlsDisabled();
      renderModSearchResults(false);
      showProgress();
      setProgress("Failed", 0, String(err));
      setModsStatus(String(err), "err");
    }
  }

  async function refreshInstalledMods() {
    const sel = getActiveSelection();
    const mcVersion = sel ? sel.mcVersion : "";
    const loader = sel ? sel.loader : state.regularLoader || "Vanilla";
    const modpackKey = sel ? sel.modpackKey : "";

    try {
      const res = await invoke("list_installed_content_cmd", {
        mcVersion,
        loader,
        modpackKey,
      });
      modsState.installedMods = res.mods || [];
      modsState.installedModpacks = res.modpacks || [];
      $("mods-installed-folder").textContent = `Folder: ${res.profile_dir}/mods`;
      renderInstalledContent();
    } catch (err) {
      $("mods-installed-list").innerHTML = `<div class="mods-empty-msg">Error: ${escapeHtml(String(err))}</div>`;
    }
  }

  function renderInstalledContent() {
    const list = $("mods-installed-list");
    list.innerHTML = "";

    if (!modsState.installedMods.length) {
      list.innerHTML = `<div class="mods-empty-msg">No .jar mods found in this profile's mods folder.</div>`;
    } else {
      for (const m of modsState.installedMods) {
        const row = document.createElement("div");
        row.className = "mod-item-card";
        const statusTag = m.enabled ? "" : `<span class="mod-pill-disabled">Disabled</span>`;

        row.innerHTML = `
          <div class="mod-item-left">
            <div class="mod-item-meta">
              <div class="mod-item-title-row">
                <span class="mod-item-title">${escapeHtml(m.filename)}</span>
                <span class="mod-item-sub">${formatBytes(m.size_bytes)}</span>
                ${statusTag}
              </div>
            </div>
          </div>
          <div class="mod-item-actions">
            <button class="btn btn-secondary btn-sm btn-toggle-mod" type="button">${m.enabled ? "Disable" : "Enable"}</button>
            <button class="btn btn-danger btn-sm btn-del-mod" type="button">Delete</button>
          </div>
        `;

        row.querySelector(".btn-toggle-mod").addEventListener("click", async () => {
          try {
            await invoke("toggle_mod_file_cmd", { path: m.path });
            await refreshInstalledMods();
          } catch (err) {
            showProgress();
            setProgress("Failed", 0, String(err));
          }
        });

        row.querySelector(".btn-del-mod").addEventListener("click", () => {
          openConfirmDialog(
            `Delete ${m.filename}?`,
            "This mod file will be permanently removed from the active profile's mods folder.",
            "Delete",
            async () => {
              try {
                await invoke("delete_mod_file_cmd", { path: m.path });
                await refreshInstalledMods();
              } catch (err) {
                showProgress();
                setProgress("Failed", 0, String(err));
              }
            }
          );
        });

        list.appendChild(row);
      }
    }

    const packsSec = $("mods-packs-section");
    const packsList = $("mods-packs-list");
    packsList.innerHTML = "";

    if (!modsState.installedModpacks.length) {
      packsSec.classList.add("hidden");
    } else {
      packsSec.classList.remove("hidden");
      for (const p of modsState.installedModpacks) {
        const prow = document.createElement("div");
        prow.className = "mod-item-card";
        prow.innerHTML = `
          <div class="mod-item-left">
            <div class="mod-item-meta">
              <div class="mod-item-title-row">
                <span class="mod-item-title">${escapeHtml(p.name)}</span>
                <span class="mod-item-sub">${escapeHtml(p.mc_version)} • ${escapeHtml(p.loader)}</span>
              </div>
            </div>
          </div>
          <div class="mod-item-actions">
            <button class="btn btn-danger btn-sm btn-del-pack" type="button">Remove Pack</button>
          </div>
        `;
        prow.querySelector(".btn-del-pack").addEventListener("click", () => {
          openConfirmDialog(
            `Remove modpack "${p.name}"?`,
            `This will delete the isolated instance folder (instances/${p.folder_name}) and remove the pack from your launcher.`,
            "Remove Pack",
            async () => {
              try {
                await invoke("delete_modpack_cmd", { packKey: p.key });
                await refreshInstalledMods();
                await refreshVersions(true);
              } catch (err) {
                showProgress();
                setProgress("Failed", 0, String(err));
              }
            }
          );
        });
        packsList.appendChild(prow);
      }
    }
  }

  // ------------------------------------------------------------------
  // Stage 4: Friends Tab (Pinggy SSH + Native Tokio Bore Tunnel)
  // ------------------------------------------------------------------
  const friendsState = {
    running: false,
    connecting: false,
    address: "",
    localPort: null,
    logs: [],
    initialized: false,
  };

  function bindFriendsEvents() {
    $("btn-friends-detect").addEventListener("click", () => detectLanPort(false));
    $("btn-friends-toggle").addEventListener("click", handleToggleTunnel);
    $("btn-friends-copy").addEventListener("click", handleCopyTunnelAddress);
    $("btn-friends-reset-relay").addEventListener("click", () => {
      if (friendsState.running || friendsState.connecting) return;
      $("friends-server-input").value = "free.pinggy.io";
      $("friends-secret-input").value = "";
    });
    $("friends-port-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter" && !friendsState.running && !friendsState.connecting) {
        handleToggleTunnel();
      }
    });
  }

  function syncFriendsConfigInputs() {
    if (!state.config) return;
    const savedServer =
      typeof state.config.tunnel_server === "string" && state.config.tunnel_server.trim()
        ? state.config.tunnel_server.trim()
        : "free.pinggy.io";
    const savedSecret =
      typeof state.config.tunnel_secret === "string" ? state.config.tunnel_secret : "";
    $("friends-server-input").value = savedServer;
    $("friends-secret-input").value = savedSecret;
  }

  function appendFriendsLog(line) {
    const clean = String(line || "").trim();
    if (!clean) return;
    friendsState.logs.push(clean);
    if (friendsState.logs.length > 60) {
      friendsState.logs = friendsState.logs.slice(-60);
    }
    const box = $("friends-log-box");
    if (box) {
      box.value = friendsState.logs.join("\n");
      box.scrollTop = box.scrollHeight;
    }
  }

  function setFriendsStatusMsg(text, kind = "") {
    const el = $("friends-status-msg");
    el.textContent = text || "";
    el.className = "friends-hint" + (kind ? ` ${kind}` : "");
  }

  function setFriendsPortHint(text, kind = "") {
    const el = $("friends-port-hint");
    el.textContent = text || "";
    el.className = "friends-hint" + (kind ? ` ${kind}` : "");
  }

  function renderFriendsUI() {
    const pill = $("friends-pill");
    const toggleBtn = $("btn-friends-toggle");
    const addrBox = $("friends-address-display");
    const copyBtn = $("btn-friends-copy");
    const portInput = $("friends-port-input");
    const detectBtn = $("btn-friends-detect");
    const serverInput = $("friends-server-input");
    const secretInput = $("friends-secret-input");
    const resetBtn = $("btn-friends-reset-relay");

    const locked = friendsState.running || friendsState.connecting;
    portInput.disabled = locked;
    detectBtn.disabled = locked;
    serverInput.disabled = locked;
    secretInput.disabled = locked;
    resetBtn.disabled = locked;

    if (friendsState.running && friendsState.address) {
      pill.textContent = "Live";
      pill.className = "friends-pill live";
      toggleBtn.textContent = "Stop Tunnel";
      toggleBtn.className = "btn btn-danger btn-sm friends-toggle-btn";
      addrBox.textContent = friendsState.address;
      addrBox.classList.add("live");
      copyBtn.disabled = false;
    } else if (friendsState.connecting || friendsState.running) {
      pill.textContent = "Connecting...";
      pill.className = "friends-pill connecting";
      toggleBtn.textContent = "Stop Tunnel";
      toggleBtn.className = "btn btn-danger btn-sm friends-toggle-btn";
      addrBox.textContent = "Allocating public address...";
      addrBox.classList.remove("live");
      copyBtn.disabled = true;
    } else {
      pill.textContent = "Offline";
      pill.className = "friends-pill offline";
      toggleBtn.textContent = "Start Tunnel";
      toggleBtn.className = "btn btn-primary btn-sm friends-toggle-btn";
      addrBox.textContent = "Not connected";
      addrBox.classList.remove("live");
      copyBtn.disabled = true;
    }
  }

  function handleTunnelEvent(payload) {
    if (!payload) return;
    const kind = String(payload.kind || "");
    const message = String(payload.message || "");

    if (kind === "log") {
      appendFriendsLog(message);
      return;
    }
    if (kind === "status") {
      friendsState.connecting = true;
      friendsState.running = true;
      setFriendsStatusMsg(message, "");
      appendFriendsLog(`[status] ${message}`);
      renderFriendsUI();
      return;
    }
    if (kind === "connected") {
      friendsState.connecting = false;
      friendsState.running = true;
      friendsState.address = String(payload.address || "");
      friendsState.localPort = payload.local_port || friendsState.localPort;
      setFriendsStatusMsg(
        `Tunnel active for localhost:${friendsState.localPort || "?"}. Share this IP with friends!`,
        "ok"
      );
      appendFriendsLog(`[connected] ${friendsState.address}`);
      renderFriendsUI();
      return;
    }
    if (kind === "stopped") {
      friendsState.connecting = false;
      friendsState.running = false;
      friendsState.address = "";
      setFriendsStatusMsg(message || "Tunnel stopped.", "");
      appendFriendsLog(`[stopped] ${message || "Tunnel stopped."}`);
      renderFriendsUI();
      return;
    }
    if (kind === "error") {
      friendsState.connecting = false;
      friendsState.running = false;
      friendsState.address = "";
      setFriendsStatusMsg(message || "Tunnel connection failed.", "err");
      appendFriendsLog(`[error] ${message}`);
      renderFriendsUI();
      const pill = $("friends-pill");
      pill.textContent = "Error";
      pill.className = "friends-pill err";
    }
  }

  async function detectLanPort(silent = false) {
    const sel = getActiveSelection();
    if (!silent) {
      $("btn-friends-detect").disabled = true;
      $("btn-friends-detect").textContent = "Scanning...";
    }
    try {
      const info = await invoke("detect_lan_port_cmd", {
        mcVersion: sel ? sel.mcVersion : null,
        loader: sel ? sel.loader : null,
        modpackKey: sel ? sel.modpackKey : null,
      });

      if (info && info.port) {
        if (!friendsState.running && !friendsState.connecting) {
          $("friends-port-input").value = String(info.port);
        }
        if (info.is_listening) {
          $("friends-port-state").textContent = `Port ${info.port} open`;
          setFriendsPortHint(
            `Detected active Minecraft LAN world on port ${info.port}.`,
            "ok"
          );
        } else {
          $("friends-port-state").textContent = `Port ${info.port} closed`;
          setFriendsPortHint(
            `Found recent LAN port ${info.port} in logs, but the world is not currently listening.`,
            "warn"
          );
        }
        return info;
      } else {
        $("friends-port-state").textContent = "Not detected";
        if (!silent) {
          setFriendsPortHint(
            "No LAN port found in logs yet. Open a world in Minecraft -> Esc -> Open to LAN, then click Auto-detect.",
            ""
          );
        }
        return null;
      }
    } catch (err) {
      if (!silent) {
        setFriendsPortHint(`Detection failed: ${err}`, "err");
      }
      return null;
    } finally {
      if (!silent) {
        $("btn-friends-detect").disabled = friendsState.running || friendsState.connecting;
        $("btn-friends-detect").textContent = "Auto-detect";
      }
    }
  }

  async function syncTunnelStatusFromBackend() {
    try {
      const st = await invoke("get_tunnel_status_cmd");
      friendsState.running = Boolean(st.running);
      friendsState.connecting = Boolean(st.running && !st.address);
      friendsState.address = st.address || "";
      friendsState.localPort = st.local_port || null;
      if (st.local_port) {
        $("friends-port-input").value = String(st.local_port);
      }
      renderFriendsUI();
    } catch {
      // Non-fatal
    }
  }

  async function handleToggleTunnel() {
    if (friendsState.running || friendsState.connecting) {
      $("btn-friends-toggle").disabled = true;
      $("btn-friends-toggle").textContent = "Stopping...";
      try {
        await invoke("stop_tunnel_cmd");
      } catch (err) {
        setFriendsStatusMsg(`Stop error: ${err}`, "err");
      } finally {
        friendsState.running = false;
        friendsState.connecting = false;
        friendsState.address = "";
        $("btn-friends-toggle").disabled = false;
        renderFriendsUI();
      }
      return;
    }

    let portStr = $("friends-port-input").value.trim();
    if (!portStr) {
      const detected = await detectLanPort(true);
      if (detected && detected.port) {
        portStr = String(detected.port);
      }
    }

    const portNum = Number(portStr);
    if (!Number.isInteger(portNum) || portNum < 1 || portNum > 65535) {
      setFriendsPortHint("Enter a valid port (1-65535) or click Auto-detect after opening to LAN.", "err");
      $("friends-port-input").focus();
      return;
    }

    // Warn gently if the local port isn't accepting connections yet, but still allow starting
    try {
      const isOpen = await invoke("check_local_port_cmd", { port: portNum });
      if (isOpen) {
        $("friends-port-state").textContent = `Port ${portNum} open`;
        setFriendsPortHint(`Local port ${portNum} is active and ready for friends.`, "ok");
      } else {
        $("friends-port-state").textContent = `Port ${portNum} waiting`;
        setFriendsPortHint(
          `Note: localhost:${portNum} is not listening yet. Make sure 'Open to LAN' is active on port ${portNum}.`,
          "warn"
        );
      }
    } catch {
      // Ignore check failure
    }

    const server = $("friends-server-input").value.trim() || "free.pinggy.io";
    const secret = $("friends-secret-input").value.trim();

    friendsState.logs = [];
    $("friends-log-box").value = "";
    friendsState.connecting = true;
    friendsState.running = true;
    friendsState.address = "";
    friendsState.localPort = portNum;
    setFriendsStatusMsg(`Starting tunnel via ${server}...`, "");
    renderFriendsUI();

    try {
      await invoke("start_tunnel_cmd", {
        localPort: portNum,
        server,
        secret,
        requestedRemotePort: 0,
      });
    } catch (err) {
      friendsState.connecting = false;
      friendsState.running = false;
      friendsState.address = "";
      setFriendsStatusMsg(String(err), "err");
      renderFriendsUI();
      const pill = $("friends-pill");
      pill.textContent = "Error";
      pill.className = "friends-pill err";
    }
  }

  async function handleCopyTunnelAddress() {
    if (!friendsState.address) return;
    try {
      await navigator.clipboard.writeText(friendsState.address);
      const btn = $("btn-friends-copy");
      btn.textContent = "Copied!";
      setTimeout(() => {
        btn.textContent = "Copy IP";
      }, 1400);
    } catch (err) {
      setFriendsStatusMsg(`Clipboard error: ${err}`, "err");
    }
  }

  // ------------------------------------------------------------------
  // Skins Overlay Logic (Online Catalog + Apply + Local PNG Upload)
  // ------------------------------------------------------------------
  const skinsState = {
    page: 1,
    hasMore: false,
    variant: "classic",
    skins: [],
    applyingId: "",
  };

  function bindSkinsEvents() {
    $("btn-skins-close").addEventListener("click", closeSkinsOverlay);
    $("btn-skins-search").addEventListener("click", () => {
      skinsState.page = 1;
      loadOnlineSkins();
    });
    $("skins-search-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") {
        skinsState.page = 1;
        loadOnlineSkins();
      }
    });
    $("btn-skin-classic").addEventListener("click", () => setSkinVariant("classic"));
    $("btn-skin-slim").addEventListener("click", () => setSkinVariant("slim"));
    $("btn-skins-prev").addEventListener("click", () => {
      if (skinsState.page > 1) {
        skinsState.page -= 1;
        loadOnlineSkins();
      }
    });
    $("btn-skins-next").addEventListener("click", () => {
      if (skinsState.hasMore) {
        skinsState.page += 1;
        loadOnlineSkins();
      }
    });
    $("btn-skins-upload").addEventListener("click", handleUploadSkinPng);
    $("btn-skins-reset").addEventListener("click", handleResetSkin);
    $("btn-skins-folder").addEventListener("click", () => openFolder("skins"));
  }

  function setSkinVariant(variant) {
    skinsState.variant = variant === "slim" ? "slim" : "classic";
    $("btn-skin-classic").classList.toggle("active", skinsState.variant === "classic");
    $("btn-skin-slim").classList.toggle("active", skinsState.variant === "slim");
  }

  function setSkinsStatus(text, kind = "") {
    const el = $("skins-status");
    el.textContent = text || "";
    el.className = "skins-status-line" + (kind ? ` ${kind}` : "");
  }

  function openSkinsOverlay() {
    if (state.busy) return;
    $("skins-overlay").classList.remove("hidden");
    if (skinsState.skins.length === 0) {
      skinsState.page = 1;
      loadOnlineSkins();
    }
  }

  function closeSkinsOverlay() {
    $("skins-overlay").classList.add("hidden");
  }

  async function loadOnlineSkins() {
    const query = $("skins-search-input").value.trim();
    setSkinsStatus("Loading online skins...", "");
    $("btn-skins-search").disabled = true;
    $("btn-skins-prev").disabled = true;
    $("btn-skins-next").disabled = true;

    try {
      const resp = await invoke("browse_skins_cmd", {
        query,
        page: skinsState.page,
      });
      skinsState.skins = resp.skins || [];
      skinsState.hasMore = Boolean(resp.has_more);
      $("skins-source-badge").textContent = resp.source_label || "Online Skins";
      $("skins-page-info").textContent = `Page ${resp.page || skinsState.page}`;
      $("btn-skins-prev").disabled = skinsState.page <= 1;
      $("btn-skins-next").disabled = !skinsState.hasMore;
      renderSkinsGrid();

      if (skinsState.skins.length > 0) {
        setSkinsStatus(
          query
            ? `Showing skins matching "${query}". Click Apply to download or set.`
            : "Choose a skin from the online catalog or enter any Minecraft nickname above.",
          ""
        );
      } else {
        setSkinsStatus("No skins found for this query.", "");
      }
    } catch (err) {
      skinsState.skins = [];
      renderSkinsGrid();
      setSkinsStatus(`Could not load skins: ${err}`, "err");
    } finally {
      $("btn-skins-search").disabled = false;
    }
  }

  function renderSkinsGrid() {
    const grid = $("skins-grid");
    grid.innerHTML = "";
    grid.scrollTop = 0;

    if (!skinsState.skins.length) {
      grid.innerHTML = `<div class="mods-empty-msg" style="grid-column: 1 / -1;">No skins found. Try another keyword or Minecraft username.</div>`;
      return;
    }

    for (const skin of skinsState.skins) {
      const card = document.createElement("div");
      card.className = "skin-card";

      const isApplying = skinsState.applyingId === skin.id;
      const disabled = Boolean(skinsState.applyingId);
      const safePreview = escapeHtml(skin.preview_url || "");
      const safeFallback = escapeHtml(skin.fallback_preview_url || "");

      card.innerHTML = `
        <div class="skin-preview-box">
          <img src="${safePreview}" alt="${escapeHtml(skin.name)}" loading="lazy" />
        </div>
        <div class="skin-card-name" title="${escapeHtml(skin.name)}">${escapeHtml(skin.name)}</div>
        <div class="skin-card-sub">${escapeHtml(skin.author)}</div>
        <button class="btn btn-primary skin-apply-btn" type="button" ${disabled ? "disabled" : ""}>
          ${isApplying ? "Applying..." : "Apply"}
        </button>
      `;

      const img = card.querySelector("img");
      img.addEventListener("error", () => {
        if (safeFallback && img.src !== safeFallback) {
          img.src = safeFallback;
        }
      });

      card.querySelector(".skin-apply-btn").addEventListener("click", () => {
        handleApplySkin(skin);
      });

      grid.appendChild(card);
    }
  }

  function renderAvatarValue(val) {
    const box = $("avatar-box");
    const uname = (state.session && state.session.username) || "Player";
    if (!val) {
      box.textContent = uname.charAt(0).toUpperCase();
      return;
    }
    if (val.startsWith("skin_sheet:")) {
      const sheetUri = val.slice("skin_sheet:".length);
      const img = new Image();
      img.onload = () => {
        const c = document.createElement("canvas");
        c.width = 32;
        c.height = 32;
        const ctx = c.getContext("2d");
        ctx.imageSmoothingEnabled = false;
        // Crop Minecraft 64x64 / 64x32 skin head (8,8,8,8) + hat overlay (40,8,8,8)
        const scale = img.width >= 64 ? img.width / 64 : 1;
        ctx.drawImage(img, 8 * scale, 8 * scale, 8 * scale, 8 * scale, 0, 0, 32, 32);
        ctx.drawImage(img, 40 * scale, 8 * scale, 8 * scale, 8 * scale, 0, 0, 32, 32);
        box.innerHTML = `<img src="${c.toDataURL("image/png")}" alt="avatar" />`;
      };
      img.src = sheetUri;
      return;
    }
    box.innerHTML = `<img src="${val}" alt="avatar" />`;
  }

  function refreshTopAvatar() {
    invoke("get_avatar")
      .then((val) => renderAvatarValue(val))
      .catch(() => {});
  }

  async function handleApplySkin(skin) {
    if (skinsState.applyingId) return;
    const sel = getActiveSelection();
    skinsState.applyingId = skin.id;
    renderSkinsGrid();
    setSkinsStatus(`Applying "${skin.name}"...`, "");

    try {
      const res = await invoke("apply_skin_cmd", {
        skinName: skin.name,
        textureUrl: skin.texture_url,
        pageUrl: skin.page_url || "",
        variant: skinsState.variant,
        mcVersion: sel ? sel.mcVersion : null,
        loader: sel ? sel.loader : null,
        modpackKey: sel ? sel.modpackKey : null,
      });

      if (res.texture_url && navigator.clipboard) {
        navigator.clipboard.writeText(res.texture_url).catch(() => {});
      }
      setSkinsStatus(res.message || `Applied "${skin.name}"!`, "ok");
      refreshTopAvatar();
    } catch (err) {
      setSkinsStatus(String(err), "err");
    } finally {
      skinsState.applyingId = "";
      renderSkinsGrid();
    }
  }

  async function handleUploadSkinPng() {
    if (skinsState.applyingId) return;
    const sel = getActiveSelection();
    try {
      const savedPath = await invoke("pick_skin_png_cmd", {
        mcVersion: sel ? sel.mcVersion : null,
        loader: sel ? sel.loader : null,
        modpackKey: sel ? sel.modpackKey : null,
      });
      if (savedPath) {
        setSkinsStatus(`Applied local skin PNG! Launch (or restart) Minecraft to see it.`, "ok");
        refreshTopAvatar();
      }
    } catch (err) {
      setSkinsStatus(`Upload failed: ${err}`, "err");
    }
  }

  async function handleResetSkin() {
    if (skinsState.applyingId) return;
    const sel = getActiveSelection();
    try {
      await invoke("clear_offline_skin_cmd", {
        mcVersion: sel ? sel.mcVersion : null,
        loader: sel ? sel.loader : null,
        modpackKey: sel ? sel.modpackKey : null,
      });
      setSkinsStatus("Offline skin reset to default Steve/Alex.", "ok");
      refreshTopAvatar();
    } catch (err) {
      setSkinsStatus(`Reset failed: ${err}`, "err");
    }
  }

  // ------------------------------------------------------------------
  // Falling Snow Animation Engine (auto-pauses when minimized or gaming)
  // ------------------------------------------------------------------
  const snowEngine = {
    canvas: null,
    ctx: null,
    flakes: [],
    rafId: null,
    lastTs: 0,
    width: 0,
    height: 0,
    initialized: false,
  };

  function createSnowflake(w, h, randomY) {
    const layer = Math.random(); // 0 = far/small, 1 = near/larger
    const radius = 1.0 + layer * 2.1;
    return {
      x: Math.random() * w,
      y: randomY ? Math.random() * h : -radius - Math.random() * 24,
      r: radius,
      speedY: 18 + layer * 34,
      driftAmp: 6 + layer * 14,
      driftFreq: 0.45 + Math.random() * 0.75,
      phase: Math.random() * Math.PI * 2,
      alpha: 0.22 + layer * 0.50,
    };
  }

  function resizeSnowCanvas() {
    if (!snowEngine.canvas || !snowEngine.ctx) return;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const w = window.innerWidth || 800;
    const h = window.innerHeight || 500;
    snowEngine.width = w;
    snowEngine.height = h;
    snowEngine.canvas.width = Math.floor(w * dpr);
    snowEngine.canvas.height = Math.floor(h * dpr);
    snowEngine.ctx.setTransform(dpr, 0, 0, dpr, 0, 0);

    const targetCount = Math.max(28, Math.min(54, Math.round((w * h) / 11000)));
    while (snowEngine.flakes.length < targetCount) {
      snowEngine.flakes.push(createSnowflake(w, h, true));
    }
    if (snowEngine.flakes.length > targetCount) {
      snowEngine.flakes.length = targetCount;
    }
  }

  function snowTick(ts) {
    if (!state.snowEnabled || document.hidden || state.gameRunning) {
      snowEngine.rafId = null;
      return;
    }
    if (!snowEngine.lastTs) snowEngine.lastTs = ts;
    const dt = Math.min(0.05, Math.max(0.001, (ts - snowEngine.lastTs) / 1000));
    snowEngine.lastTs = ts;

    const ctx = snowEngine.ctx;
    const w = snowEngine.width;
    const h = snowEngine.height;
    ctx.clearRect(0, 0, w, h);

    const isCrimson = state.theme === "crimson";
    const tSec = ts * 0.001;

    for (const f of snowEngine.flakes) {
      f.y += f.speedY * dt;
      const swayX = Math.sin(tSec * f.driftFreq + f.phase) * f.driftAmp * dt;
      f.x += swayX + 4 * dt;

      if (f.y - f.r > h) {
        f.y = -f.r - Math.random() * 14;
        f.x = Math.random() * w;
      }
      if (f.x > w + f.r) f.x = -f.r;
      if (f.x < -f.r) f.x = w + f.r;

      ctx.beginPath();
      ctx.arc(f.x, f.y, f.r, 0, Math.PI * 2);
      ctx.fillStyle = isCrimson
        ? `rgba(255, 232, 238, ${f.alpha.toFixed(2)})`
        : `rgba(255, 255, 255, ${f.alpha.toFixed(2)})`;
      ctx.fill();
    }

    snowEngine.rafId = window.requestAnimationFrame(snowTick);
  }

  function syncSnowPlayback() {
    if (!snowEngine.initialized) return;
    const shouldRun = Boolean(state.snowEnabled && !document.hidden && !state.gameRunning);
    if (shouldRun) {
      if (snowEngine.canvas) snowEngine.canvas.classList.remove("hidden");
      if (!snowEngine.rafId) {
        snowEngine.lastTs = 0;
        snowEngine.rafId = window.requestAnimationFrame(snowTick);
      }
    } else {
      if (snowEngine.rafId) {
        window.cancelAnimationFrame(snowEngine.rafId);
        snowEngine.rafId = null;
      }
      if (snowEngine.ctx) {
        snowEngine.ctx.clearRect(0, 0, snowEngine.width, snowEngine.height);
      }
      if (snowEngine.canvas) {
        snowEngine.canvas.classList.toggle("hidden", !state.snowEnabled);
      }
    }
  }

  function initSnowEngine() {
    if (snowEngine.initialized) return;
    const canvas = $("snow-canvas");
    if (!canvas) return;
    const ctx = canvas.getContext("2d");
    if (!ctx) return;

    snowEngine.canvas = canvas;
    snowEngine.ctx = ctx;
    snowEngine.initialized = true;
    resizeSnowCanvas();
    window.addEventListener("resize", resizeSnowCanvas);
    document.addEventListener("visibilitychange", syncSnowPlayback);
    syncSnowPlayback();
  }

  function applySnowUI(enabled) {
    state.snowEnabled = Boolean(enabled);
    const btn = $("btn-snow-toggle");
    if (btn) btn.classList.toggle("active", state.snowEnabled);
    syncSnowPlayback();
  }

  async function handleToggleSnow() {
    applySnowUI(!state.snowEnabled);
    try {
      const saved = await invoke("set_snow_cmd", { enabled: state.snowEnabled });
      if (state.config) {
        state.config.snow_enabled = saved;
      }
    } catch {
      // Visual state stays updated
    }
  }

  // ------------------------------------------------------------------
  // AI Modpack & Quest Generator Logic (Stage A)
  // ------------------------------------------------------------------
  const aiState = {
    generating: false,
    installing: false,
    installProgress: 0,
    previewTab: "mods", // "mods" | "quests" | "report"
    blueprint: null,
    pendingBrief: null,
    lockedIds: new Set(),
    excludedIds: new Set(),
    compat: null,
    selectorsSeeded: false,
  };

  function bindAiEvents() {
    $("btn-ai-generate").addEventListener("click", () => handleAiGenerate(false));
    $("btn-ai-cancel").addEventListener("click", handleAiCancel);
    $("btn-ai-continue-brief").addEventListener("click", handleContinueWithBrief);
    $("btn-ai-regenerate").addEventListener("click", () => handleAiGenerate(true));

    $("ai-prompt-input").addEventListener("keydown", (e) => {
      if (e.key === "Enter") handleAiGenerate(false);
    });
    $("ai-loader-select").addEventListener("change", () => {
      updateModsTargetBadge();
      checkAiCompatibility();
    });
    $("ai-mc-select").addEventListener("change", () => {
      updateModsTargetBadge();
      checkAiCompatibility();
    });
    $("ai-mod-count").addEventListener("change", () => {
      updateAiQuestEstimateLabel();
      checkAiCompatibility();
    });
    $("cb-ai-quests").addEventListener("change", updateAiQuestEstimateLabel);
    updateAiQuestEstimateLabel();

    $("btn-ai-preview-mods").addEventListener("click", () => switchAiPreviewTab("mods"));
    $("btn-ai-preview-quests").addEventListener("click", () => switchAiPreviewTab("quests"));
    $("btn-ai-preview-report").addEventListener("click", () => switchAiPreviewTab("report"));
    $("btn-ai-install").addEventListener("click", handleAiInstall);
    $("btn-ai-fail-retry").addEventListener("click", () => handleAiGenerate(true));
    $("btn-ai-status-retry").addEventListener("click", () => handleAiGenerate(Boolean(aiState.blueprint)));
    $("btn-ai-fallback-deep-check").addEventListener("click", handleFallbackDeepCheck);
    $("btn-ai-harness-logs").addEventListener("click", openLatestAttemptLogsDir);
    $("btn-ai-conflict-lab").addEventListener("click", handleRunConflictLab);

    // Reveal dev-only Conflict Lab button only when launched in debug build or with --debug
    invoke("is_debug_mode_cmd")
      .then((isDbg) => {
        if (isDbg) $("btn-ai-conflict-lab").classList.remove("hidden");
      })
      .catch(() => {});

    $("btn-ai-fail-logs").addEventListener("click", openLatestAttemptLogsDir);


    // EULA consent overlay
    $("cb-set-allow-server").addEventListener("change", (e) => {
      if (e.target.checked && !(state.config && state.config.ai_eula_accepted)) {
        e.target.checked = false;
        $("eula-overlay").classList.remove("hidden");
      }
    });
    $("btn-eula-read").addEventListener("click", () => {
      invoke("open_external_url", { url: "https://aka.ms/MinecraftEULA" }).catch(() => {});
    });
    $("btn-eula-cancel").addEventListener("click", () => {
      $("eula-overlay").classList.add("hidden");
      $("cb-set-allow-server").checked = false;
    });
    $("btn-eula-accept").addEventListener("click", async () => {
      try {
        state.config = await invoke("accept_ai_eula_cmd");
        $("cb-set-allow-server").checked = true;
        $("eula-overlay").classList.add("hidden");
      } catch (err) {
        setJavaStatus(String(err), "err");
        $("eula-overlay").classList.add("hidden");
      }
    });

    document.querySelectorAll(".ai-example-chip").forEach((chip) => {
      chip.addEventListener("click", () => {
        $("ai-prompt-input").value = chip.dataset.prompt || "";
        $("ai-prompt-input").focus();
      });
    });
  }

  const RECOMMENDED_MC_PATCHES = {
    "1.21": "1.21.1",
    "1.20": "1.20.1",
    "1.19": "1.19.2",
    "1.19.1": "1.19.2",
    "1.18": "1.18.2",
    "1.18.1": "1.18.2",
    "1.16": "1.16.5",
    "1.12": "1.12.2",
  };
  const RECOMMENDED_PATCH_SET = new Set(["1.21.1", "1.20.1", "1.19.2", "1.18.2", "1.16.5", "1.12.2"]);

  function updateAiQuestEstimateLabel() {
    const lbl = $("ai-quests-toggle-label");
    if (!lbl) return;
    const enabled = Boolean($("cb-ai-quests") && $("cb-ai-quests").checked);
    if (!enabled) {
      lbl.textContent = "FTB Quests";
      return;
    }
    const minMods = parseInt($("ai-mod-count").value, 10) || 15;
    const estModChapters = Math.max(4, Math.min(30, Math.floor(minMods / 4)));
    const estQuests = 10 + estModChapters * 8;
    lbl.textContent = `FTB Quests (~${estQuests} est.)`;
  }

  function promptSmokeConsentOnce() {
    return new Promise((resolve) => {
      const overlay = $("smoke-consent-overlay");
      if (!overlay) {
        resolve("skip");
        return;
      }
      overlay.classList.remove("hidden");
      const cleanup = () => {
        overlay.classList.add("hidden");
        $("btn-smoke-opt-server").onclick = null;
        $("btn-smoke-opt-client").onclick = null;
        $("btn-smoke-opt-skip").onclick = null;
        $("btn-smoke-opt-cancel").onclick = null;
        $("btn-smoke-eula-read").onclick = null;
      };
      $("btn-smoke-eula-read").onclick = () => {
        invoke("open_external_url", { url: "https://aka.ms/MinecraftEULA" }).catch(() => {});
      };
      $("btn-smoke-opt-server").onclick = () => {
        cleanup();
        resolve("server");
      };
      $("btn-smoke-opt-client").onclick = () => {
        cleanup();
        resolve("client");
      };
      $("btn-smoke-opt-skip").onclick = () => {
        cleanup();
        resolve("skip");
      };
      $("btn-smoke-opt-cancel").onclick = () => {
        cleanup();
        resolve("cancel");
      };
    });
  }

  function syncAiSelectorsFromPlay() {
    const mcSelect = $("ai-mc-select");
    const loaderSelect = $("ai-loader-select");
    if (!mcSelect || !loaderSelect) return;

    if (state.allVersions && state.allVersions.length > 0 && mcSelect.options.length <= 8) {
      const releases = state.allVersions
        .filter((v) => !v.is_modpack && v.type === "release")
        .slice(0, 28)
        .map((v) => v.id);
      if (releases.length > 0) {
        const prevVal = mcSelect.value;
        mcSelect.innerHTML = "";
        for (const vid of releases) {
          const opt = document.createElement("option");
          opt.value = vid;
          opt.textContent = RECOMMENDED_PATCH_SET.has(vid) ? `${vid} (Recommended)` : vid;
          mcSelect.appendChild(opt);
        }
        if (releases.includes(prevVal)) {
          mcSelect.value = prevVal;
        }
      }
    }

    if (!aiState.selectorsSeeded) {
      aiState.selectorsSeeded = true;
      const sel = getActiveSelection();
      if (sel && sel.loader) {
        const validLoaders = ["Forge", "Fabric", "NeoForge", "Quilt"];
        if (validLoaders.includes(sel.loader)) {
          loaderSelect.value = sel.loader;
        } else if (sel.loader === "ForgeOptiFine") {
          loaderSelect.value = "Forge";
        } else {
          loaderSelect.value = "NeoForge";
        }
      }
      // Default to the newest patch version of the family (e.g. 1.21 -> 1.21.1)
      let desiredMc = sel && sel.mcVersion ? sel.mcVersion : "1.21.1";
      if (RECOMMENDED_MC_PATCHES[desiredMc]) {
        desiredMc = RECOMMENDED_MC_PATCHES[desiredMc];
      }
      const major = parseInt(desiredMc.split(".")[0], 10);
      const hasOpt = Array.from(mcSelect.options).some((o) => o.value === desiredMc);
      if (hasOpt && major === 1) {
        mcSelect.value = desiredMc;
      } else if (Array.from(mcSelect.options).some((o) => o.value === "1.21.1")) {
        mcSelect.value = "1.21.1";
      } else if (Array.from(mcSelect.options).some((o) => o.value === "1.20.1")) {
        mcSelect.value = "1.20.1";
      }
    }

    checkAiCompatibility();
  }

  async function checkAiCompatibility() {
    const mcVersion = $("ai-mc-select").value || "1.21.1";
    const loader = $("ai-loader-select").value || "NeoForge";
    const minMods = parseInt($("ai-mod-count").value, 10) || 15;
    const icon = $("ai-compat-icon");
    const banner = $("ai-compat-banner");

    try {
      const res = await invoke("check_ai_compatibility_cmd", {
        mcVersion,
        loader,
        minMods,
      });
      aiState.compat = res;

      const recTarget = res.recommended_mc_version || RECOMMENDED_MC_PATCHES[mcVersion] || "";
      if (res.level === "warn" || res.level === "error") {
        icon.className = `ai-compat-icon ${res.level}`;
        icon.textContent = res.level === "error" ? "✕" : "!";
        icon.title = `${res.message} ${res.suggestion}`.trim();
        banner.className = `ai-compat-banner ${res.level}`;
        const msgText = res.suggestion ? `${res.message} ${res.suggestion}` : res.message;
        banner.innerHTML = "";
        const span = document.createElement("span");
        span.textContent = msgText;
        banner.appendChild(span);

        if (recTarget && recTarget !== mcVersion) {
          const swBtn = document.createElement("button");
          swBtn.type = "button";
          swBtn.className = "ai-compat-switch-btn";
          swBtn.textContent = `Switch to ${recTarget}`;
          swBtn.addEventListener("click", () => {
            const mcSelect = $("ai-mc-select");
            if (!Array.from(mcSelect.options).some((o) => o.value === recTarget)) {
              const opt = document.createElement("option");
              opt.value = recTarget;
              opt.textContent = `${recTarget} (Recommended)`;
              mcSelect.insertBefore(opt, mcSelect.firstChild);
            }
            mcSelect.value = recTarget;
            checkAiCompatibility();
          });
          banner.appendChild(swBtn);
        }
      } else {
        icon.className = "ai-compat-icon hidden";
        banner.className = "ai-compat-banner hidden";
        banner.textContent = "";
      }
    } catch {
      icon.className = "ai-compat-icon hidden";
      banner.className = "ai-compat-banner hidden";
    }
  }

  function resetAiStages(visible) {
    const bar = $("ai-stages-bar");
    bar.classList.toggle("hidden", !visible);
    bar.querySelectorAll(".ai-stage-pill").forEach((pill) => {
      pill.className = "ai-stage-pill";
    });
    const testLbl = $("ai-stage-test-label");
    if (testLbl) testLbl.textContent = "Test launch";
  }

  function updateAiStagePill(stage, stageState, detail) {
    const bar = $("ai-stages-bar");
    if (!bar) return;
    bar.classList.remove("hidden");
    const pill = bar.querySelector(`.ai-stage-pill[data-stage="${stage}"]`);
    if (pill) {
      pill.className = `ai-stage-pill ${stageState || ""}`.trim();
      if (detail) pill.title = detail;
      if (stage === "test") {
        const lbl = $("ai-stage-test-label");
        if (lbl) {
          lbl.textContent = detail && detail.toLowerCase().includes("attempt")
            ? detail
            : stageState === "done"
            ? "Test launch ✓"
            : stageState === "error"
            ? "Test launch ✕"
            : "Test launch";
        }
      }
    }
  }

  function setAiControlsLocked(locked) {
    $("btn-ai-generate").disabled = locked;
    $("btn-ai-generate").textContent = locked ? "Working..." : "✦ Generate";
    $("btn-ai-cancel").classList.toggle("hidden", !locked);
    $("btn-ai-cancel").disabled = !locked;
    $("ai-prompt-input").disabled = locked;
    $("ai-loader-select").disabled = locked;
    $("ai-mc-select").disabled = locked;
    $("ai-mod-count").disabled = locked;
    $("cb-ai-review-brief").disabled = locked;
    $("cb-ai-quests").disabled = locked;
    const regenBtn = $("btn-ai-regenerate");
    if (regenBtn) regenBtn.disabled = locked;
  }

  function setAiStatus(text, kind = "", showRetry = false) {
    const el = $("ai-status");
    let msg = String(text || "");
    if (/api\s*key/i.test(msg)) {
      msg = "AI service is unavailable, try again later";
      showRetry = true;
    }
    el.textContent = msg;
    el.className = "mods-status-line flex-1" + (kind ? ` ${kind}` : "");
    const retryBtn = $("btn-ai-status-retry");
    if (retryBtn) {
      const needRetry = showRetry || (kind === "err" && /unavailable|try again later/i.test(msg));
      retryBtn.classList.toggle("hidden", !needRetry || aiState.generating || aiState.installing);
    }
  }

  function openLatestAttemptLogsDir() {
    const rep = aiState.blueprint && aiState.blueprint.validation_report;
    const attempts = (rep && rep.smoke_attempts) || [];
    const lastAtt = attempts.length > 0 ? attempts[attempts.length - 1] : null;
    const dir = (lastAtt && lastAtt.attempt_dir) || (rep && rep.log_session_dir) || null;
    invoke("open_ai_logs_dir_cmd", { path: dir }).catch((e) => setAiStatus(String(e), "err"));
  }

  async function handleFallbackDeepCheck() {
    if (!aiState.blueprint || aiState.generating || aiState.installing || state.busy) return;
    aiState.generating = true;
    setAiControlsLocked(true);
    $("btn-ai-fallback-deep-check").disabled = true;
    showProgress();
    setAiStatus("Running fallback Client Deep Check (S2) in temporary sandbox...", "");
    setProgress("Starting fallback S2 Deep Check...", 0.15, "");
    try {
      const updated = await invoke("run_ai_deep_check_cmd", { blueprint: aiState.blueprint });
      aiState.blueprint = updated;
      renderAiBlueprint();
      const vStatus = updated.verification_status || "unverified";
      setAiStatus(
        vStatus === "verified"
          ? `Deep Check (S2) PASSED for "${updated.pack_name}"!`
          : vStatus === "failed"
          ? `Deep Check (S2) detected a PACK_ERROR — install is blocked.`
          : `Deep Check (S2) did not complete cleanly (UNVERIFIED).`,
        vStatus === "verified" ? "ok" : "err"
      );
      setProgress("Deep Check complete", 1.0, "");
      scheduleHideProgress(1400);
    } catch (err) {
      setAiStatus(String(err), "err", true);
    } finally {
      aiState.generating = false;
      setAiControlsLocked(false);
      $("btn-ai-fallback-deep-check").disabled = false;
      resetAiInstallButton();
    }
  }

  async function handleRunConflictLab() {
    if (aiState.generating || aiState.installing || state.busy) return;
    aiState.generating = true;
    setAiControlsLocked(true);
    showProgress();
    setAiStatus("Conflict Lab running (Tech & RPG briefs across loaders)... This may take several minutes.", "");
    setProgress("Starting Conflict Lab...", 0.05, "");
    try {
      const lab = await invoke("run_conflict_lab_cmd", { maxRuns: 8, minMods: 50 });
      const topRank = (lab.ranked_failure_classes || [])
        .slice(0, 3)
        .map((r) => `${r.failure_class} (${r.count})`)
        .join(", ");
      setAiStatus(
        `Conflict Lab done: ${lab.verified_count}/${lab.total_runs} verified, ${lab.unverified_count} unverified, ${lab.failed_count} failed.${topRank ? ` Top failures: ${topRank}.` : ""} Saved in ${lab.report_dir}`,
        lab.failed_count === 0 ? "ok" : ""
      );
      setProgress("Conflict Lab finished", 1.0, "");
      scheduleHideProgress(1800);
      invoke("open_ai_logs_dir_cmd", { path: lab.report_dir }).catch(() => {});
    } catch (err) {
      setAiStatus(String(err), "err");
    } finally {
      aiState.generating = false;
      setAiControlsLocked(false);
      resetAiInstallButton();
    }
  }

  function switchAiPreviewTab(tab) {
    aiState.previewTab = tab === "quests" ? "quests" : tab === "report" ? "report" : "mods";
    $("btn-ai-preview-mods").classList.toggle("active", aiState.previewTab === "mods");
    $("btn-ai-preview-quests").classList.toggle("active", aiState.previewTab === "quests");
    $("btn-ai-preview-report").classList.toggle("active", aiState.previewTab === "report");
    $("ai-mods-list").classList.toggle("hidden", aiState.previewTab !== "mods");
    $("ai-quests-list").classList.toggle("hidden", aiState.previewTab !== "quests");
    $("ai-report-view").classList.toggle("hidden", aiState.previewTab !== "report");
  }

  function updateAiInstallButtonProgress(ratio) {
    const btn = $("btn-ai-install");
    if (!btn || !aiState.installing) return;
    aiState.installProgress = ratio;
    const pct = Math.round(Math.max(0, Math.min(1, Number(ratio || 0))) * 100);
    btn.className = "btn btn-sm ai-install-btn btn-progress-active";
    btn.innerHTML = `<span class="btn-progress-fill" style="width: ${pct}%"></span><span class="btn-progress-label">${pct > 0 ? `Installing ${pct}%` : "Installing..."}</span>`;
  }

  function resetAiInstallButton() {
    const btn = $("btn-ai-install");
    if (!btn) return;
    const vStatus = aiState.blueprint ? (aiState.blueprint.verification_status || "unverified") : "unverified";
    const selCount = aiState.blueprint
      ? (aiState.blueprint.mods || []).filter((m) => m.selected).length
      : 0;

    if (vStatus === "failed") {
      btn.className = "btn btn-danger btn-sm ai-install-btn";
      btn.textContent = "Install Blocked (Failed)";
      btn.title = "Cannot install a pack that failed V1-V6 or smoke testing.";
      btn.disabled = true;
      return;
    }

    if (vStatus === "verified") {
      btn.className = "btn btn-primary btn-sm ai-install-btn";
      btn.textContent = "Install Verified Pack";
      btn.title = "All deterministic checks (V1-V6) and smoke test passed.";
    } else {
      btn.className = "btn btn-sm ai-install-btn btn-warn";
      btn.textContent = "Install (unverified)";
      btn.title = "Deterministic checks (V1-V6) passed, but smoke test has not been run.";
    }
    btn.disabled = state.busy || aiState.generating || aiState.installing || selCount === 0;
  }

  async function handleAiCancel() {
    if (!aiState.generating) return;
    $("btn-ai-cancel").disabled = true;
    setAiStatus("Cancelling generation and cleaning temp folders...", "");
    try {
      await invoke("cancel_ai_generation_cmd");
    } catch {
      // Non-fatal
    }
  }

  async function handleAiGenerate(isRegenerate = false) {
    if (aiState.generating || aiState.installing || state.busy) return;
    const prompt = $("ai-prompt-input").value.trim();
    if (!prompt && !aiState.pendingBrief) {
      setAiStatus("Please describe your modpack theme first (e.g. Dark fantasy RPG with bosses).", "err");
      $("ai-prompt-input").focus();
      return;
    }

    const mcVersion = $("ai-mc-select").value || "1.20.1";
    const loader = $("ai-loader-select").value || "Forge";
    const rawCount = parseInt($("ai-mod-count").value, 10);
    const modCount = Number.isFinite(rawCount) ? Math.max(15, Math.min(500, rawCount)) : 15;
    const includeQuests = Boolean($("cb-ai-quests").checked);
    const reviewBrief = Boolean($("cb-ai-review-brief").checked) && !isRegenerate;

    // Pre-check compatibility guard before starting
    await checkAiCompatibility();
    if (aiState.compat && !aiState.compat.ok) {
      setAiStatus(`${aiState.compat.message} ${aiState.compat.suggestion}`, "err");
      return;
    }

    // One-time "Enable test run" consent dialog on first generation when no smoke test is enabled yet
    const cfg = state.config || {};
    const hasSmokeEnabled = (cfg.ai_allow_test_server && cfg.ai_eula_accepted) || cfg.ai_deep_check;
    if (!cfg.ai_smoke_prompted && !hasSmokeEnabled) {
      const choice = await promptSmokeConsentOnce();
      if (choice === "cancel") return;
      try {
        state.config = await invoke("set_ai_smoke_choice_cmd", { mode: choice });
        const cbSrv = $("cb-set-allow-server");
        const cbDeep = $("cb-set-deep-check");
        if (cbSrv) cbSrv.checked = Boolean(state.config.ai_allow_test_server);
        if (cbDeep) cbDeep.checked = Boolean(state.config.ai_deep_check);
      } catch (err) {
        setAiStatus(String(err), "err");
      }
    }

    if (!isRegenerate) {
      aiState.lockedIds.clear();
      aiState.excludedIds.clear();
      aiState.pendingBrief = null;
    }

    aiState.generating = true;
    setAiControlsLocked(true);
    resetAiStages(true);
    showProgress();

    // Optional two-step Review Brief mode: pause after Agent 1 so user can edit brief JSON
    if (reviewBrief) {
      setAiStatus("Agent 1: Building structured ModpackBrief for your review...", "");
      setProgress("Agent 1: Improving prompt...", 0.12, "");
      try {
        const brief = await invoke("enhance_ai_prompt_cmd", {
          prompt,
          mcVersion,
          loader,
          modCount,
          includeQuests,
        });
        aiState.pendingBrief = brief;
        $("ai-brief-editor").value = JSON.stringify(brief, null, 2);
        $("ai-brief-pill").textContent = "Awaiting review";
        $("ai-brief-details").classList.remove("hidden");
        $("ai-brief-details").open = true;
        $("ai-brief-actions").classList.remove("hidden");
        setAiStatus("Review or edit the ModpackBrief above, then click 'Continue with Brief'.", "ok");
        setProgress("Brief ready for review", 1.0, "");
        scheduleHideProgress(1200);
      } catch (err) {
        setAiStatus(String(err), "err");
        setProgress("Failed", 0, String(err));
      } finally {
        aiState.generating = false;
        setAiControlsLocked(false);
        resetAiInstallButton();
      }
      return;
    }

    // Parse edited brief if regenerating with an existing edited brief
    let briefOverride = null;
    if (isRegenerate && $("ai-brief-editor").value.trim()) {
      try {
        briefOverride = JSON.parse($("ai-brief-editor").value);
      } catch {
        briefOverride = aiState.blueprint ? aiState.blueprint.brief : null;
      }
    }

    await runFullGeneration(prompt, mcVersion, loader, modCount, includeQuests, briefOverride);
  }

  async function handleContinueWithBrief() {
    if (aiState.generating || aiState.installing || state.busy) return;
    let parsedBrief;
    try {
      parsedBrief = JSON.parse($("ai-brief-editor").value);
    } catch (err) {
      setAiStatus(`Invalid ModpackBrief JSON: ${err.message}`, "err");
      return;
    }

    const prompt = $("ai-prompt-input").value.trim() || parsedBrief.theme || parsedBrief.title || "";
    const mcVersion = $("ai-mc-select").value || "1.20.1";
    const loader = $("ai-loader-select").value || "Forge";
    const rawCount = parseInt($("ai-mod-count").value, 10);
    const modCount = Number.isFinite(rawCount) ? Math.max(15, Math.min(500, rawCount)) : 15;
    const includeQuests = Boolean($("cb-ai-quests").checked);

    $("ai-brief-actions").classList.add("hidden");
    $("ai-brief-details").open = false;
    $("ai-brief-pill").textContent = "Confirmed";

    aiState.generating = true;
    setAiControlsLocked(true);
    resetAiStages(true);
    showProgress();

    await runFullGeneration(prompt, mcVersion, loader, modCount, includeQuests, parsedBrief);
  }

  async function runFullGeneration(prompt, mcVersion, loader, modCount, includeQuests, briefOverride) {
    setAiStatus(`Building validated ${modCount}+ content mod ${loader} ${mcVersion} modpack...`, "");
    setProgress("Starting Stage A pipeline...", 0.06, "");

    try {
      const bp = await invoke("generate_ai_modpack_cmd", {
        prompt,
        mcVersion,
        loader,
        modCount,
        includeQuests,
        briefOverride: briefOverride || null,
        lockedIds: Array.from(aiState.lockedIds),
        excludedIds: Array.from(aiState.excludedIds),
      });

      aiState.blueprint = bp;
      aiState.pendingBrief = bp.brief || null;
      if (bp.brief) {
        $("ai-brief-editor").value = JSON.stringify(bp.brief, null, 2);
        $("ai-brief-pill").textContent = bp.brief.title || "Ready";
        $("ai-brief-details").classList.remove("hidden");
        $("ai-brief-actions").classList.add("hidden");
      }

      renderAiBlueprint();
      const libCount = (bp.libraries || []).length;
      const qCount = countBlueprintQuests(bp);
      const vStatus = bp.verification_status || "unverified";
      if (vStatus === "failed") {
        switchAiPreviewTab("report");
        setAiStatus(
          `Validation FAILED for "${bp.pack_name}" — install is blocked. Inspect the Validation tab or click "Try again".`,
          "err"
        );
        setProgress("Validation failed — install blocked", 1.0, "");
      } else if (vStatus === "verified") {
        setAiStatus(
          `Verified "${bp.pack_name}" (smoke test passed): ${bp.mods.length} content mods + ${libCount} libraries${qCount > 0 ? ` + ${qCount} quests` : ""}.`,
          "ok"
        );
        setProgress("Verified modpack ready", 1.0, "");
        scheduleHideProgress(1400);
      } else {
        setAiStatus(
          `Validated "${bp.pack_name}" (unverified — enable 'Allow test server' in Settings to smoke-test): ${bp.mods.length} content mods + ${libCount} libraries${qCount > 0 ? ` + ${qCount} quests` : ""}.`,
          "ok"
        );
        setProgress("Blueprint ready (unverified)", 1.0, "");
        scheduleHideProgress(1400);
      }
    } catch (err) {
      const msg = String(err);
      setAiStatus(msg, msg.toLowerCase().includes("cancelled") ? "" : "err");
      showProgress();
      setProgress(msg.toLowerCase().includes("cancelled") ? "Cancelled" : "Failed", 0, msg);
    } finally {
      aiState.generating = false;
      setAiControlsLocked(false);
      resetAiInstallButton();
    }
  }

  function countBlueprintQuests(bp) {
    if (!bp || !bp.chapters) return 0;
    return bp.chapters.reduce((acc, ch) => acc + ((ch.quests && ch.quests.length) || 0), 0);
  }

  function renderAiBlueprint() {
    const bp = aiState.blueprint;
    if (!bp) {
      $("ai-result-panel").classList.add("hidden");
      $("ai-empty-state").classList.remove("hidden");
      return;
    }

    $("ai-empty-state").classList.add("hidden");
    $("ai-result-panel").classList.remove("hidden");

    $("ai-pack-name-input").value = bp.pack_name || "AI Modpack";
    const lvTag = bp.loader_version ? ` ${bp.loader_version}` : "";
    $("ai-engine-badge").textContent = `${bp.engine_used || "Stage B"} • ${bp.mc_version} ${bp.loader}${lvTag}`;
    $("ai-pack-summary").textContent = bp.summary || "";
    updateModsTargetBadge();

    const vStatus = bp.verification_status || "unverified";
    const vBadge = $("ai-verify-badge");
    if (vBadge) {
      vBadge.className = `ai-verify-badge ${vStatus}`;
      vBadge.textContent =
        vStatus === "verified"
          ? "Verified ✓"
          : vStatus === "failed"
          ? "Verification Failed ✕"
          : "Unverified";
    }
    const rep = bp.validation_report;
    const smokeCls = (rep && rep.smoke_classification) || "NOT_TESTED";
    const failBanner = $("ai-failure-banner");
    if (failBanner) {
      failBanner.classList.toggle("hidden", vStatus !== "failed");
      if (vStatus === "failed") {
        const failedCheck = rep && rep.checks ? rep.checks.find((c) => !c.passed) : null;
        const lastFail =
          rep && rep.smoke_attempts && rep.smoke_attempts.length > 0
            ? rep.smoke_attempts[rep.smoke_attempts.length - 1].summary
            : failedCheck
            ? `[${failedCheck.code}] ${failedCheck.summary}`
            : "Pack failed deterministic checks (V1-V7) or smoke testing.";
        $("ai-failure-msg").textContent = lastFail;
      }
    }

    const harnessBanner = $("ai-harness-banner");
    if (harnessBanner) {
      const showHarness = vStatus === "unverified" && smokeCls === "HARNESS_ERROR";
      harnessBanner.classList.toggle("hidden", !showHarness);
      if (showHarness) {
        $("ai-harness-msg").textContent =
          (rep && rep.harness_error) || "Test environment problem — the pack passed V1-V7 and was not modified.";
        const deepBtn = $("btn-ai-fallback-deep-check");
        if (deepBtn) {
          deepBtn.classList.toggle("hidden", !(state.config && state.config.ai_deep_check));
        }
      }
    }

    const shortfallBanner = $("ai-shortfall-banner");
    if (shortfallBanner) {
      const sfMsg = (rep && rep.min_mods_shortfall_banner) || "";
      shortfallBanner.classList.toggle("hidden", !sfMsg);
      if (sfMsg) $("ai-shortfall-msg").textContent = sfMsg;
    }

    const auditEl = $("ai-audit-line");
    if (auditEl) {
      if (bp.audit_summary) {
        auditEl.textContent = `${vStatus === "failed" ? "✕" : vStatus === "verified" ? "✓" : "!"} ${bp.audit_summary}`;
        auditEl.style.color =
          vStatus === "failed"
            ? "var(--text-error)"
            : vStatus === "verified"
            ? "var(--text-ok)"
            : "var(--text-warn)";
        auditEl.classList.remove("hidden");
      } else {
        auditEl.textContent = "";
        auditEl.classList.add("hidden");
      }
    }

    const selectedCount = (bp.mods || []).filter((m) => m.selected).length;
    const libCount = (bp.libraries || []).length;
    const totalQuests = countBlueprintQuests(bp);
    $("btn-ai-preview-mods").textContent = `Mods (${selectedCount} + ${libCount} libs)`;
    $("btn-ai-preview-quests").textContent = `Quests (${totalQuests})`;
    const repPassed = bp.validation_report ? bp.validation_report.passed : true;
    $("btn-ai-preview-report").textContent = repPassed ? "Validation ✓" : "Validation !";

    // Render content mods + auto-libraries list
    const modsList = $("ai-mods-list");
    modsList.innerHTML = "";
    const modsFrag = document.createDocumentFragment();

    for (const m of bp.mods || []) {
      const card = document.createElement("div");
      card.className = "mod-item-card";
      const initial = escapeHtml((m.title || "?").charAt(0).toUpperCase());
      const safeIcon = m.icon_url && /^https?:\/\//i.test(m.icon_url) ? escapeHtml(m.icon_url) : "";
      const iconHtml = safeIcon
        ? `<img src="${safeIcon}" alt="" loading="lazy" onerror="this.remove()" />`
        : initial;
      const isLocked = aiState.lockedIds.has(m.project_id) || Boolean(m.locked);
      const sideLabel = m.side || "both";
      const roleLabel = m.role || "content";

      card.innerHTML = `
        <div class="mod-item-left">
          <input class="ai-mod-check" type="checkbox" ${m.selected ? "checked" : ""} />
          <div class="mod-icon">${iconHtml}</div>
          <div class="mod-item-meta">
            <div class="mod-item-title-row">
              <span class="mod-item-title">${escapeHtml(m.title)}</span>
              <span class="ai-role-badge">${escapeHtml(roleLabel)}</span>
              <span class="ai-side-badge ${sideLabel === "client" ? "client" : ""}">${escapeHtml(sideLabel)}</span>
              <span class="mod-item-sub">${formatDownloads(m.downloads)}</span>
            </div>
            <div class="mod-item-desc" title="${escapeHtml(m.reason || m.description)}">${escapeHtml(m.reason || m.description)}</div>
          </div>
        </div>
        <div class="ai-mod-card-actions">
          <button class="btn-micro btn-ai-lock ${isLocked ? "locked" : ""}" type="button" title="Keep this mod when regenerating">${isLocked ? "Locked" : "Lock"}</button>
          <button class="btn-micro danger btn-ai-exclude" type="button" title="Exclude this mod from pack and future regenerations">Exclude</button>
        </div>
      `;

      const cb = card.querySelector(".ai-mod-check");
      cb.addEventListener("change", () => {
        m.selected = cb.checked;
        const cnt = (bp.mods || []).filter((x) => x.selected).length;
        $("btn-ai-preview-mods").textContent = `Mods (${cnt} + ${libCount} libs)`;
        resetAiInstallButton();
      });

      const lockBtn = card.querySelector(".btn-ai-lock");
      lockBtn.addEventListener("click", () => {
        if (aiState.lockedIds.has(m.project_id)) {
          aiState.lockedIds.delete(m.project_id);
          m.locked = false;
          lockBtn.classList.remove("locked");
          lockBtn.textContent = "Lock";
        } else {
          aiState.lockedIds.add(m.project_id);
          aiState.excludedIds.delete(m.project_id);
          m.locked = true;
          m.selected = true;
          cb.checked = true;
          lockBtn.classList.add("locked");
          lockBtn.textContent = "Locked";
        }
      });

      card.querySelector(".btn-ai-exclude").addEventListener("click", () => {
        aiState.excludedIds.add(m.project_id);
        aiState.lockedIds.delete(m.project_id);
        bp.mods = (bp.mods || []).filter((x) => x.project_id !== m.project_id);
        renderAiBlueprint();
        setAiStatus(`Excluded "${m.title}". Click Regenerate to replace it, or Install as-is.`, "");
      });

      modsFrag.appendChild(card);
    }

    if (libCount > 0) {
      const div = document.createElement("div");
      div.className = "ai-libs-divider";
      div.textContent = `AUTO-ADDED REQUIRED LIBRARIES (${libCount} — NOT COUNTED IN MIN MODS)`;
      modsFrag.appendChild(div);

      for (const lib of bp.libraries || []) {
        const lcard = document.createElement("div");
        lcard.className = "mod-item-card";
        lcard.innerHTML = `
          <div class="mod-item-left">
            <div class="mod-item-meta">
              <div class="mod-item-title-row">
                <span class="mod-item-title">${escapeHtml(lib.title)}</span>
                <span class="ai-role-badge">library</span>
                <span class="mod-item-sub">${escapeHtml(lib.filename || "")}</span>
              </div>
              <div class="mod-item-desc">${escapeHtml(lib.reason || "Required dependency")}</div>
            </div>
          </div>
        `;
        modsFrag.appendChild(lcard);
      }
    }
    modsList.appendChild(modsFrag);

    // Render quests list
    const questsList = $("ai-quests-list");
    questsList.innerHTML = "";
    if (!bp.chapters || bp.chapters.length === 0) {
      questsList.innerHTML = `<div class="mods-empty-msg">FTB Quests are disabled for this modpack. Check "FTB Quests" and regenerate to include quests.</div>`;
    } else {
      const qFrag = document.createDocumentFragment();
      for (const ch of bp.chapters) {
        const chBox = document.createElement("div");
        chBox.className = "ai-quest-chapter";
        chBox.innerHTML = `
          <div class="ai-chapter-head">
            <span class="ai-chapter-title">${escapeHtml(ch.title)}</span>
            <span class="micro-label">${(ch.quests || []).length} quests</span>
          </div>
          ${ch.description ? `<div class="ai-chapter-desc">${escapeHtml(ch.description)}</div>` : ""}
        `;
        for (const q of ch.quests || []) {
          const qRow = document.createElement("div");
          qRow.className = "ai-quest-row";
          const targetShort = q.target ? q.target.replace("minecraft:", "") : "start";
          qRow.innerHTML = `
            <div class="ai-quest-info">
              <div class="ai-quest-title">${escapeHtml(q.title)} <span class="micro-label">(${escapeHtml(q.task_type)}: ${escapeHtml(targetShort)})</span></div>
              <div class="ai-quest-desc">${escapeHtml(q.description)}</div>
            </div>
            <span class="ai-quest-xp">+${Number(q.reward_xp || 0)} XP</span>
          `;
          chBox.appendChild(qRow);
        }
        qFrag.appendChild(chBox);
      }
      questsList.appendChild(qFrag);
    }

    // Render deterministic Validation Report (V1-V5)
    renderValidationReport(bp.validation_report);

    switchAiPreviewTab(aiState.previewTab);
    resetAiInstallButton();
  }

  function formatAttemptDiagnosticsClipboard(att) {
    const parts = [
      `=== Attempt #${att.attempt} [${att.kind}] (${att.classification || (att.passed ? "PASS" : "FAIL")}) ===`,
      `Summary: ${att.summary || ""}`,
      `Duration: ${Number(att.duration_secs || 0).toFixed(2)}s | Exit code: ${att.exit_code ?? "none"} | Timed out: ${Boolean(att.timed_out)}`,
      att.attempt_dir ? `Attempt folder: ${att.attempt_dir}` : "",
      att.command_display ? `Command:\n${att.command_display}` : "",
      att.java_version_output ? `Java version:\n${att.java_version_output}` : "",
      att.stderr_preview && att.stderr_preview.length
        ? `Stderr (first ${att.stderr_preview.length} lines):\n${att.stderr_preview.join("\n")}`
        : "",
      att.stdout_preview && att.stdout_preview.length
        ? `Stdout (first ${att.stdout_preview.length} lines):\n${att.stdout_preview.join("\n")}`
        : "",
      att.exception_chain && att.exception_chain.length
        ? `Exceptions:\n${att.exception_chain.join("\n")}`
        : "",
    ].filter(Boolean);
    return parts.join("\n\n");
  }

  function renderValidationReport(report) {
    const view = $("ai-report-view");
    view.innerHTML = "";
    if (!report) {
      view.innerHTML = `<div class="mods-empty-msg">No validation report available yet.</div>`;
      return;
    }

    const smokeAttempts = report.smoke_attempts || [];
    const smokeCls = (report.smoke_classification || "NOT_TESTED").toUpperCase();
    const smokeBadgeHtml =
      smokeCls === "HARNESS_ERROR"
        ? `<span class="ai-smoke-status not-tested">HARNESS_ERROR (${smokeAttempts.length} boot(s))</span>`
        : smokeAttempts.length === 0 || smokeCls === "NOT_TESTED"
        ? `<span class="ai-smoke-status not-tested">NOT TESTED</span>`
        : smokeCls === "PASS"
        ? `<span class="ai-smoke-status tested-ok">${smokeAttempts.length} smoke boot(s) — PASS</span>`
        : `<span class="ai-smoke-status tested-fail">${smokeAttempts.length} smoke boot(s) — PACK_ERROR</span>`;

    const loaderVerHtml = report.resolved_loader_version
      ? `• Loader build: <strong>${escapeHtml(report.resolved_loader_version)}</strong>`
      : "";

    const topCard = document.createElement("div");
    topCard.className = "ai-report-card";
    topCard.innerHTML = `
      <div class="ai-report-row">
        <strong>${escapeHtml(report.summary || "Validation Summary")}</strong>
        <div class="ai-report-btn-row">
          <button id="btn-open-ai-logs" class="btn-micro" type="button">Open logs</button>
          <button id="btn-open-conflict-rules" class="btn-micro" type="button">Edit conflict_rules.json</button>
        </div>
      </div>
      <div class="micro-label">
        Status: <strong>${escapeHtml((report.verification_status || "unverified").toUpperCase())}</strong>
        ${loaderVerHtml}
        • Content mods: ${report.content_mods_count}
        • Auto-libraries: ${report.libraries_count}
        • Smoke test: ${smokeBadgeHtml}
        ${report.best_known_restored ? `• <strong>Best-known V1-V7 pack restored</strong>` : ""}
        ${report.ai_rules_added > 0 ? `• Learned rules added: ${report.ai_rules_added}` : ""}
      </div>
    `;
    topCard.querySelector("#btn-open-conflict-rules").addEventListener("click", () => {
      invoke("open_conflict_rules_cmd").catch((err) => setAiStatus(String(err), "err"));
    });
    topCard.querySelector("#btn-open-ai-logs").addEventListener("click", openLatestAttemptLogsDir);
    view.appendChild(topCard);

    // Checks V1-V7 + S1 + S2
    for (const chk of report.checks || []) {
      const card = document.createElement("div");
      card.className = "ai-report-card";
      const st = chk.status || (chk.passed ? "pass" : "fail");
      const badgeCls = st === "warn" ? "warn" : st === "fail" ? "fail" : "pass";
      const badgeTxt =
        st === "warn"
          ? chk.code === "S1" || chk.code === "S2"
            ? smokeCls === "HARNESS_ERROR"
              ? "HARNESS ERROR"
              : "NOT TESTED"
            : "WARN"
          : st === "fail"
          ? "FAIL"
          : "PASS";
      const detailsHtml =
        chk.details && chk.details.length
          ? `<ul class="ai-report-details-list">${chk.details.map((d) => `<li>${escapeHtml(d)}</li>`).join("")}</ul>`
          : "";
      card.innerHTML = `
        <div class="ai-report-row">
          <span><span class="ai-report-code ${badgeCls}">[${escapeHtml(chk.code)}]</span> <strong>${escapeHtml(chk.name)}</strong></span>
          <span class="ai-report-code ${badgeCls}">${badgeTxt}</span>
        </div>
        <div class="micro-label">${escapeHtml(chk.summary)}</div>
        ${detailsHtml}
      `;
      view.appendChild(card);
    }

    // V6 Constraint Failures & Actions Table (Mod | Requirement | Actual | Action)
    const constraints = report.constraint_failures || [];
    if (constraints.length > 0) {
      const v6Card = document.createElement("div");
      v6Card.className = "ai-report-card";
      const rowsHtml = constraints
        .map((c) => {
          const actRaw = (c.action_taken || "failed").toLowerCase();
          const actLabel = actRaw.replace(/_/g, " ");
          const modLabel =
            c.mod_title && c.mod_title !== c.mod_id
              ? `${escapeHtml(c.mod_title)} <span class="micro-label">(${escapeHtml(c.mod_id)})</span>`
              : `<code>${escapeHtml(c.mod_id || c.mod_title)}</code>`;
          const reqLabel = `<code>${escapeHtml(c.dependency)} ${escapeHtml(c.required_range)}</code>`;
          const actVer = `<code>${escapeHtml(c.actual_version || "missing")}</code>`;
          return `
            <tr>
              <td>${modLabel}</td>
              <td>${reqLabel}</td>
              <td>${actVer}</td>
              <td><span class="v6-action-pill ${escapeHtml(actRaw)}" title="${escapeHtml(c.suggested_fix || "")}">${escapeHtml(actLabel)}</span></td>
            </tr>
          `;
        })
        .join("");

      v6Card.innerHTML = `
        <div class="ai-report-row">
          <strong>V6 Version &amp; Loader Constraints (${constraints.length})</strong>
        </div>
        <div class="ai-v6-table-wrap">
          <table class="ai-v6-table">
            <thead>
              <tr>
                <th>Mod</th>
                <th>Requirement</th>
                <th>Actual</th>
                <th>Action</th>
              </tr>
            </thead>
            <tbody>${rowsHtml}</tbody>
          </table>
        </div>
      `;
      view.appendChild(v6Card);
    }

    // V7 Static Bytecode, Mixin & Environment Findings
    const v7Findings = report.v7_findings || [];
    if (v7Findings.length > 0) {
      const v7Card = document.createElement("div");
      v7Card.className = "ai-report-card";
      const v7Rows = v7Findings
        .map(
          (f) => `
          <tr>
            <td><code>${escapeHtml(f.kind)}</code></td>
            <td>${escapeHtml(f.mod_a)} vs ${escapeHtml(f.mod_b)}</td>
            <td><code>${escapeHtml(f.target)}</code></td>
            <td><span class="v6-action-pill ${f.severity === "high" ? "dropped" : "replaced"}">${escapeHtml(f.action_taken)}</span></td>
          </tr>
        `
        )
        .join("");
      v7Card.innerHTML = `
        <div class="ai-report-row">
          <strong>V7 Static Class, Mixin &amp; Environment Findings (${v7Findings.length})</strong>
        </div>
        <div class="ai-v6-table-wrap">
          <table class="ai-v6-table">
            <thead>
              <tr>
                <th>Kind</th>
                <th>Mods</th>
                <th>Target</th>
                <th>Action</th>
              </tr>
            </thead>
            <tbody>${v7Rows}</tbody>
          </table>
        </div>
      `;
      view.appendChild(v7Card);
    }

    // Repair Timeline (per iteration: signature, suspected mods with evidence, action, result)
    const timeline = report.timeline || [];
    if (timeline.length > 0) {
      const tlCard = document.createElement("div");
      tlCard.className = "ai-report-card";
      const tlRows = timeline
        .map((t) => {
          const modsStr = (t.suspected_mods || []).join(", ") || "—";
          const evStr = (t.evidence || []).slice(0, 2).join(" | ");
          const resCls = t.result === "PASS" ? "replaced" : t.result === "RETRIED" ? "dropped" : "failed";
          return `
            <tr>
              <td>#${t.iteration}</td>
              <td><code>${escapeHtml(t.failure_signature || "—")}</code></td>
              <td><strong>${escapeHtml(modsStr)}</strong>${evStr ? `<div class="micro-label">${escapeHtml(evStr)}</div>` : ""}</td>
              <td>${escapeHtml(t.action || "—")}${t.why_no_action ? `<div class="micro-label">(${escapeHtml(t.why_no_action)})</div>` : ""}</td>
              <td><span class="v6-action-pill ${resCls}">${escapeHtml(t.result || "")}</span></td>
            </tr>
          `;
        })
        .join("");
      tlCard.innerHTML = `
        <div class="ai-report-row"><strong>Repair Timeline (${timeline.length})</strong></div>
        <div class="ai-v6-table-wrap">
          <table class="ai-v6-table">
            <thead>
              <tr>
                <th>Iter</th>
                <th>Signature</th>
                <th>Suspected Mods &amp; Evidence</th>
                <th>Action</th>
                <th>Result</th>
              </tr>
            </thead>
            <tbody>${tlRows}</tbody>
          </table>
        </div>
      `;
      view.appendChild(tlCard);
    }

    // Smoke Test Attempts (Baseline / S1 / S2 / Bisect) with Command + 15-line Stderr/Stdout + Copy Diagnostics + Open Attempt Folder
    if (smokeAttempts.length > 0) {
      for (const att of smokeAttempts) {
        const card = document.createElement("div");
        card.className = "ai-report-card";
        const cls = (att.classification || (att.passed ? "PASS" : "PACK_ERROR")).toLowerCase();
        const codeCls = cls === "pass" ? "pass" : cls === "pack_error" ? "fail" : "warn";
        const culpritsHtml =
          att.culprit_mod_ids && att.culprit_mod_ids.length
            ? `<div class="micro-label">Attributed mod IDs: <strong>${escapeHtml(att.culprit_mod_ids.join(", "))}</strong></div>`
            : "";
        const cmdHtml = att.command_display
          ? `<div class="ai-diag-cmd" title="Exact launch command">${escapeHtml(att.command_display)}</div>`
          : "";
        const stderrHtml =
          att.stderr_preview && att.stderr_preview.length
            ? `<div class="ai-diag-preview" title="First ${att.stderr_preview.length} lines of stderr">${escapeHtml(att.stderr_preview.join("\n"))}</div>`
            : "";
        const stdoutHtml =
          (!att.stderr_preview || !att.stderr_preview.length) && att.stdout_preview && att.stdout_preview.length
            ? `<div class="ai-diag-preview stdout" title="First ${att.stdout_preview.length} lines of stdout">${escapeHtml(att.stdout_preview.join("\n"))}</div>`
            : "";
        const excHtml =
          att.exception_chain && att.exception_chain.length
            ? `<div class="ai-exc-box">${escapeHtml(att.exception_chain.slice(0, 8).join("\n"))}</div>`
            : "";

        card.innerHTML = `
          <div class="ai-report-row">
            <span>
              <span class="ai-report-code ${codeCls}">[${escapeHtml(att.kind)} #${att.attempt}]</span>
              <span class="ai-cls-pill ${escapeHtml(cls)}">${escapeHtml(att.classification || (att.passed ? "PASS" : "FAIL"))}</span>
              ${escapeHtml(att.summary)}
            </span>
            <div class="ai-report-btn-row">
              <button class="btn-micro btn-copy-att-diag" type="button">Copy diagnostics</button>
              ${att.attempt_dir || att.log_file ? `<button class="btn-micro btn-open-att-dir" type="button">Open logs</button>` : ""}
            </div>
          </div>
          ${cmdHtml}
          ${culpritsHtml}
          ${stderrHtml}
          ${stdoutHtml}
          ${excHtml}
        `;

        const copyBtn = card.querySelector(".btn-copy-att-diag");
        if (copyBtn) {
          copyBtn.addEventListener("click", async () => {
            try {
              await navigator.clipboard.writeText(formatAttemptDiagnosticsClipboard(att));
              copyBtn.textContent = "Copied!";
              setTimeout(() => {
                copyBtn.textContent = "Copy diagnostics";
              }, 1400);
            } catch (e) {
              setAiStatus(`Clipboard error: ${e}`, "err");
            }
          });
        }
        const openBtn = card.querySelector(".btn-open-att-dir");
        if (openBtn) {
          openBtn.addEventListener("click", () => {
            if (att.attempt_dir) {
              invoke("open_ai_logs_dir_cmd", { path: att.attempt_dir }).catch((e) => setAiStatus(String(e), "err"));
            } else if (att.log_file) {
              invoke("open_file_path", { path: att.log_file }).catch((e) => setAiStatus(String(e), "err"));
            }
          });
        }
        view.appendChild(card);
      }
    }

    // Removed / Replaced Mod Actions Summary
    const modChanges = (report.actions || []).filter((a) => a.op === "removed" || a.op === "replaced");
    if (modChanges.length > 0) {
      const acard = document.createElement("div");
      acard.className = "ai-report-card";
      acard.innerHTML = `
        <div class="ai-report-row"><strong>Removed &amp; Replaced Mods (${modChanges.length})</strong></div>
        <ul class="ai-report-details-list">${modChanges
          .map((a) => `<li><strong>[${escapeHtml(a.stage)}] ${escapeHtml(a.op)}:</strong> ${escapeHtml(a.mod_title)} — ${escapeHtml(a.reason)}</li>`)
          .join("")}</ul>
      `;
      view.appendChild(acard);
    }

    if (report.warnings && report.warnings.length > 0) {
      const wcard = document.createElement("div");
      wcard.className = "ai-report-card";
      wcard.innerHTML = `
        <div class="ai-report-row"><strong>Warnings (${report.warnings.length})</strong></div>
        <ul class="ai-report-details-list">${report.warnings.map((w) => `<li>${escapeHtml(w)}</li>`).join("")}</ul>
      `;
      view.appendChild(wcard);
    }
  }

  async function handleAiInstall() {
    if (!aiState.blueprint || aiState.installing || aiState.generating || state.busy) return;
    if ((aiState.blueprint.verification_status || "").toLowerCase() === "failed") {
      setAiStatus("Install blocked: this modpack FAILED validation (V1-V6 or smoke test). Click 'Try again' to rebuild.", "err");
      return;
    }
    const editedName = $("ai-pack-name-input").value.trim();
    const payload = {
      ...aiState.blueprint,
      pack_name: editedName || aiState.blueprint.pack_name || "AI Modpack",
    };

    aiState.installing = true;
    aiState.installProgress = 0.04;
    state.busy = true;
    state.wasDownloading = true;
    syncPlayControlsDisabled();
    $("btn-ai-generate").disabled = true;
    $("btn-ai-install").disabled = true;
    updateAiInstallButtonProgress(0.04);
    showProgress();
    setProgress(`Installing AI modpack "${payload.pack_name}"...`, 0.04, "");
    setAiStatus(`Downloading mods, libraries, quests, and ${payload.loader} for "${payload.pack_name}"...`, "");

    try {
      const res = await invoke("install_ai_modpack_cmd", { blueprint: payload });
      aiState.installing = false;
      aiState.installProgress = 0;
      state.busy = false;
      state.wasDownloading = false;
      syncPlayControlsDisabled();
      $("btn-ai-generate").disabled = false;
      resetAiInstallButton();

      if (res.quests_count > 0) {
        $("btn-ai-preview-quests").textContent = `Quests (${res.quests_count})`;
      }
      const questNote =
        res.quests_count > 0
          ? res.ftb_quests_installed
            ? ` + ${res.quests_count} FTB Quests (${res.mod_chapters_count || 0} mod chapters)`
            : ` + ${res.quests_count} in-game quests`
          : "";
      setAiStatus(
        `Installed "[Pack] ${res.pack_name}" (${res.mods_installed} files${questNote})! Select it on the Play tab to launch.`,
        "ok"
      );
      setProgress(`Installed ${res.pack_name}`, 1.0, "");
      scheduleHideProgress(1800);

      await refreshVersions(true);
    } catch (err) {
      aiState.installing = false;
      aiState.installProgress = 0;
      state.busy = false;
      state.wasDownloading = false;
      syncPlayControlsDisabled();
      $("btn-ai-generate").disabled = false;
      resetAiInstallButton();
      showProgress();
      setProgress("Failed", 0, String(err));
      setAiStatus(String(err), "err");
    }
  }

  const $ = (id) => document.getElementById(id);

  // ------------------------------------------------------------------
  // Initialization & Tauri Event Listeners (0% idle CPU)
  // ------------------------------------------------------------------
  async function init() {
    bindEvents();
    bindModsEvents();
    bindAiEvents();
    bindFriendsEvents();
    bindSkinsEvents();
    initSnowEngine();

    await listen("ms-device-code", (event) => {
      const { user_code, verification_uri } = event.payload;
      state.msUserCode = user_code || "";
      state.msVerifyUri = verification_uri || "https://www.microsoft.com/link";
      $("ms-code-value").textContent = state.msUserCode;
      $("ms-code-box").classList.remove("hidden");
      $("ms-hint").textContent = "Code copied! Paste it on the opened Microsoft page to continue.";
      $("ms-hint").style.color = "var(--text-ok)";
      copyAndOpenMsLink();
    });

    await listen("ms-status", (event) => {
      $("ms-hint").textContent = String(event.payload || "");
      $("ms-hint").style.color = "var(--text-secondary)";
    });

    await listen("launcher-progress", (event) => {
      const { status, progress } = event.payload || {};
      const statusText = String(status || "");
      const ratio = Math.max(0, Math.min(1, Number(progress || 0)));
      const low = statusText.toLowerCase();
      if (
        state.busy &&
        (low.startsWith("downloading") ||
          low.startsWith("installing") ||
          low.startsWith("running") ||
          low.startsWith("resolving") ||
          low.startsWith("verifying"))
      ) {
        state.wasDownloading = true;
        showProgress();
      }
      setProgress(statusText, ratio, "");

      if (aiState.installing) {
        updateAiInstallButtonProgress(ratio);
        if (statusText) setAiStatus(statusText, "");
      } else if (aiState.generating) {
        if (statusText) setAiStatus(statusText, "");
      } else if (modsState.installingId) {
        updateInstallButtonProgress(ratio);
        if (statusText) setModsStatus(statusText, "");
      } else if (state.playButtonProgressMode) {
        updatePlayButtonProgress(ratio);
      }
    });

    await listen("game-started", () => {
      state.gameRunning = true;
      syncSnowPlayback();
      clearPlayButtonProgress();
      $("btn-play").disabled = true;
      $("btn-play").textContent = "Running";
      if (state.wasDownloading || !$("progress-panel").classList.contains("hidden")) {
        setProgress("Download complete — Minecraft is running", 1.0, "");
        scheduleHideProgress(900);
      } else {
        hideProgress();
      }
      state.wasDownloading = false;
      refreshVersions(true);
    });

    await listen("game-exited", (event) => {
      state.gameRunning = false;
      syncSnowPlayback();
      const code = Number((event.payload && event.payload.exit_code) ?? 0);
      setPlayBusy(false);
      refreshVersions(true);
      if (code === 0) {
        setProgress("Ready", 0, "");
        hideProgress();
      } else {
        showProgress();
        setProgress(
          `Game exited (code ${code})`,
          0,
          `Minecraft closed unexpectedly with exit code ${code}.`
        );
      }
    });

    await listen("game-crash", (event) => {
      state.gameRunning = false;
      syncSnowPlayback();
      state.wasDownloading = false;
      setPlayBusy(false);
      refreshVersions(true);
      const analysis = event.payload;
      if (analysis) {
        showProgress();
        setProgress(analysis.category || "Launch Error", 0, analysis.summary || "");
        openCrashDialog(analysis);
      }
    });

    await listen("repair-done", (event) => {
      state.wasDownloading = false;
      setPlayBusy(false);
      refreshVersions(true);
      showProgress();
      setProgress(String(event.payload || "Verified"), 1.0, "");
      scheduleHideProgress(1600);
    });

    await listen("tunnel-event", (event) => {
      handleTunnelEvent(event.payload);
    });

    await listen("ai-stage", (event) => {
      const p = event.payload || {};
      if (p.stage) {
        updateAiStagePill(String(p.stage), String(p.state || ""), String(p.detail || ""));
      }
    });

    await listen("launcher-error", (event) => {
      state.wasDownloading = false;
      setPlayBusy(false);
      showProgress();
      setProgress("Failed", 0, String(event.payload || "Unexpected launcher error."));
    });

    setLoginChecking(true);
    try {
      const initData = await invoke("get_initial_state");
      state.config = initData.config;
      state.defaultGameDir = initData.default_game_dir;
      state.systemRamMb = Math.max(2048, initData.system_ram_mb || 8192);
      state.regularLoader = state.config.selected_loader || "Vanilla";

      if (state.config.ms_client_id) {
        $("ms-client-id").value = state.config.ms_client_id;
      }

      applyThemeUI(state.config.theme || "dark");
      applySnowUI(state.config.snow_enabled !== false);
      syncPlayControlsFromConfig();
      syncFriendsConfigInputs();

      if (initData.restored && initData.restored.session) {
        enterMainScreen(initData.restored);
      } else {
        setLoginChecking(false);
      }
    } catch (err) {
      setLoginChecking(false);
      setLoginError(`Initialization error: ${err}`);
    }
  }

  // ------------------------------------------------------------------
  // Event Binding
  // ------------------------------------------------------------------
  function bindEvents() {
    // Auth mode switcher
    document.querySelectorAll(".auth-tab").forEach((btn) => {
      btn.addEventListener("click", () => selectAuthMode(btn.dataset.mode));
    });

    $("btn-login-ely").addEventListener("click", handleElyLogin);
    $("ely-username").addEventListener("keydown", (e) => {
      if (e.key === "Enter") handleElyLogin();
    });
    $("ely-password").addEventListener("keydown", (e) => {
      if (e.key === "Enter") handleElyLogin();
    });

    $("btn-login-ms").addEventListener("click", handleMsLogin);
    $("btn-ms-copy-open").addEventListener("click", copyAndOpenMsLink);

    $("btn-login-guest").addEventListener("click", handleGuestLogin);
    $("guest-nickname").addEventListener("keydown", (e) => {
      if (e.key === "Enter") handleGuestLogin();
    });

    // Main tabs
    document.querySelectorAll(".nav-tab").forEach((btn) => {
      btn.addEventListener("click", () => switchMainTab(btn.dataset.tab));
    });

    // Header actions
    $("btn-open-skins").addEventListener("click", openSkinsOverlay);
    $("btn-open-settings").addEventListener("click", openSettings);
    $("btn-logout").addEventListener("click", handleLogout);

    // Play tab selectors & filters
    $("version-select").addEventListener("change", handleVersionChange);
    $("loader-select").addEventListener("change", handleLoaderChange);
    $("cb-releases").addEventListener("change", handleFiltersChange);
    $("cb-snapshots").addEventListener("change", handleFiltersChange);
    $("cb-old").addEventListener("change", handleFiltersChange);

    // Play tab buttons
    $("btn-open-game-dir").addEventListener("click", () => openFolder("game"));
    $("btn-open-mods-dir").addEventListener("click", () => openFolder("mods"));
    $("btn-open-logs").addEventListener("click", () => openFolder("logs"));

    $("btn-play").addEventListener("click", () => handlePlay(false));
    $("btn-repair").addEventListener("click", handleRepair);
    $("btn-delete-version").addEventListener("click", handleDeleteVersionPrompt);
    $("btn-disable-mods").addEventListener("click", handleDisableAllModsPrompt);

    $("btn-theme-dark").addEventListener("click", () => handleSelectTheme("dark"));
    $("btn-theme-crimson").addEventListener("click", () => handleSelectTheme("crimson"));
    $("btn-theme-transparent").addEventListener("click", () => handleSelectTheme("transparent"));
    $("btn-snow-toggle").addEventListener("click", handleToggleSnow);

    // Settings overlay
    $("set-ram-slider").addEventListener("input", (e) => {
      const slider = e.target;
      const mb = Number(slider.value);
      $("set-ram-val").textContent = `${mb} MB (${(mb / 1024).toFixed(1)} GB)`;
      updateRamSliderFill(slider);
    });
    $("btn-browse-game").addEventListener("click", async () => {
      const picked = await invoke("pick_game_folder", {
        initialDir: $("set-game-dir").value || state.defaultGameDir,
      });
      if (picked) $("set-game-dir").value = picked;
    });
    $("btn-default-game").addEventListener("click", () => {
      $("set-game-dir").value = state.defaultGameDir;
    });

    $("btn-java-auto").addEventListener("click", () => setSettingsJavaMode("auto"));
    $("btn-java-custom").addEventListener("click", () => setSettingsJavaMode("custom"));
    $("btn-browse-java").addEventListener("click", async () => {
      const picked = await invoke("pick_java_file", {
        initialPath: $("set-java-path").value || "",
      });
      if (picked) {
        $("set-java-path").value = picked;
        setJavaStatus("", "");
      }
    });
    $("btn-test-java").addEventListener("click", handleTestJava);
    $("btn-settings-cancel").addEventListener("click", closeSettings);
    $("btn-settings-save").addEventListener("click", handleSaveSettings);

    // Confirm overlay
    $("btn-confirm-cancel").addEventListener("click", closeConfirmDialog);
    $("btn-confirm-ok").addEventListener("click", () => {
      const cb = state.confirmCallback;
      closeConfirmDialog();
      if (cb) cb();
    });

    // Crash overlay
    $("btn-crash-open-log").addEventListener("click", handleCrashOpenLog);
    $("btn-crash-copy-log").addEventListener("click", handleCrashCopyLog);
    $("btn-crash-open-report").addEventListener("click", handleCrashOpenReport);
    $("btn-crash-no-mods").addEventListener("click", () => {
      closeCrashDialog();
      if (state.lastLaunchCtx) {
        executeLaunch(state.lastLaunchCtx, true);
      }
    });
    $("btn-crash-close").addEventListener("click", closeCrashDialog);
  }

  // ------------------------------------------------------------------
  // Progress Panel Helpers
  // ------------------------------------------------------------------
  function showProgress() {
    if (state.hideProgressTimer) {
      clearTimeout(state.hideProgressTimer);
      state.hideProgressTimer = null;
    }
    $("progress-panel").classList.remove("hidden");
  }

  function hideProgress() {
    if (state.hideProgressTimer) {
      clearTimeout(state.hideProgressTimer);
      state.hideProgressTimer = null;
    }
    $("progress-panel").classList.add("hidden");
  }

  function scheduleHideProgress(delayMs) {
    if (state.hideProgressTimer) clearTimeout(state.hideProgressTimer);
    state.hideProgressTimer = setTimeout(() => {
      state.hideProgressTimer = null;
      hideProgress();
    }, delayMs);
  }

  function setProgress(status, ratio, errorText) {
    const pct = Math.round(Math.max(0, Math.min(1, ratio)) * 100);
    $("progress-status").textContent = status || "Ready";
    $("progress-percent").textContent = `${pct}%`;
    $("progress-fill").style.width = `${pct}%`;
    if (errorText !== undefined) {
      $("progress-error").textContent = errorText || "";
    }
  }

  // ------------------------------------------------------------------
  // Auth Screen Logic
  // ------------------------------------------------------------------
  function setLoginError(msg) {
    $("login-error").textContent = msg || "";
  }

  function setLoginChecking(checking) {
    $("login-screen").classList.remove("hidden");
    $("main-screen").classList.add("hidden");
    $("ms-code-box").classList.add("hidden");

    const disabled = checking;
    document.querySelectorAll(".auth-tab").forEach((b) => (b.disabled = disabled));
    $("ely-username").disabled = disabled;
    $("ely-password").disabled = disabled;
    $("ms-client-id").disabled = disabled;
    $("guest-nickname").disabled = disabled;
    $("btn-login-ely").disabled = disabled;
    $("btn-login-ms").disabled = disabled;
    $("btn-login-guest").disabled = disabled;

    if (checking) {
      $("login-subtitle").textContent = "Checking saved session...";
      $("btn-login-ely").textContent = "Please wait...";
    } else {
      $("btn-login-ely").textContent = "Log in with Ely.by";
      $("btn-login-ms").textContent = "Sign in with Microsoft";
      $("btn-login-ms").className = "btn btn-primary btn-block";
      $("btn-login-guest").textContent = "Continue as Guest";
      selectAuthMode(state.authMode);
    }
  }

  function selectAuthMode(mode) {
    if (state.busy && mode !== state.authMode) {
      if (state.msPolling) {
        invoke("cancel_microsoft_login").catch(() => {});
      } else {
        return;
      }
    }
    state.authMode = mode;
    setLoginError("");

    document.querySelectorAll(".auth-tab").forEach((b) => {
      b.classList.toggle("active", b.dataset.mode === mode);
    });

    $("form-elyby").classList.toggle("hidden", mode !== "elyby");
    $("form-microsoft").classList.toggle("hidden", mode !== "microsoft");
    $("form-guest").classList.toggle("hidden", mode !== "guest");

    if (mode === "microsoft") {
      $("login-subtitle").textContent = "Sign in with your Microsoft account";
    } else if (mode === "guest") {
      $("login-subtitle").textContent = "Play offline without registration";
    } else {
      $("login-subtitle").textContent = "Sign in with your Ely.by account";
    }
  }

  async function handleElyLogin() {
    if (state.busy) return;
    const username = $("ely-username").value.trim();
    const password = $("ely-password").value;
    if (!username || !password) {
      setLoginError("Please enter both your login/email and password.");
      return;
    }

    state.busy = true;
    setLoginError("");
    $("btn-login-ely").disabled = true;
    $("btn-login-ely").textContent = "Signing in...";
    $("ely-username").disabled = true;
    $("ely-password").disabled = true;

    try {
      const res = await invoke("login_ely", { username, password });
      $("ely-password").value = "";
      state.busy = false;
      enterMainScreen(res);
    } catch (err) {
      state.busy = false;
      setLoginChecking(false);
      setLoginError(String(err));
    }
  }

  async function handleGuestLogin() {
    if (state.busy) return;
    const nickname = $("guest-nickname").value.trim();
    setLoginError("");
    try {
      const res = await invoke("login_guest", { nickname });
      enterMainScreen(res);
    } catch (err) {
      setLoginError(String(err));
      $("guest-nickname").focus();
    }
  }

  async function handleMsLogin() {
    if (state.msPolling) {
      await invoke("cancel_microsoft_login").catch(() => {});
      return;
    }
    if (state.busy) return;

    const clientId = $("ms-client-id").value.trim();
    if (!clientId) {
      setLoginError("Enter an Azure App Client ID (portal.azure.com -> App registrations).");
      $("ms-client-id").focus();
      return;
    }

    state.busy = true;
    state.msPolling = true;
    setLoginError("");
    $("ms-client-id").disabled = true;
    $("btn-login-ms").textContent = "Cancel Microsoft Sign-In";
    $("btn-login-ms").className = "btn btn-danger btn-block";
    $("ms-hint").textContent = "Requesting Microsoft sign-in code...";
    $("ms-hint").style.color = "var(--text-secondary)";

    try {
      const res = await invoke("login_microsoft", { clientId });
      state.busy = false;
      state.msPolling = false;
      enterMainScreen(res);
    } catch (err) {
      state.busy = false;
      state.msPolling = false;
      setLoginChecking(false);
      setLoginError(String(err));
    }
  }

  function copyAndOpenMsLink() {
    if (state.msUserCode && navigator.clipboard) {
      navigator.clipboard.writeText(state.msUserCode).catch(() => {});
    }
    invoke("open_external_url", { url: state.msVerifyUri }).catch(() => {});
  }

  // ------------------------------------------------------------------
  // Main Screen & Versions Engine
  // ------------------------------------------------------------------
  function enterMainScreen(res) {
    state.session = res.session;
    $("login-screen").classList.add("hidden");
    $("main-screen").classList.remove("hidden");
    hideProgress();

    const uname = res.session.username || "Player";
    $("nickname-label").textContent = uname;
    $("account-badge").textContent = res.note || res.badge || "Ely.by";
    $("avatar-box").textContent = uname.charAt(0).toUpperCase();

    syncPlayControlsFromConfig();
    refreshVersions(false);

    refreshTopAvatar();
  }

  function syncPlayControlsFromConfig() {
    if (!state.config) return;
    $("ram-badge").textContent = `RAM: ${state.config.ram_mb} MB`;
    state.regularLoader = state.config.selected_loader || "Vanilla";
    $("loader-select").value = state.regularLoader;
    $("cb-releases").checked = Boolean(state.config.show_releases);
    $("cb-snapshots").checked = Boolean(state.config.show_snapshots);
    $("cb-old").checked = Boolean(state.config.show_old_versions);
  }

  function entryKey(v) {
    return v.is_modpack ? `pack:${v.modpack_key}` : `ver:${v.id}`;
  }

  async function refreshVersions(preserveCurrent) {
    if (!state.busy) {
      $("version-select").disabled = true;
      $("loader-select").disabled = true;
      $("btn-play").disabled = true;
      $("btn-repair").disabled = true;
      $("btn-delete-version").disabled = true;
      if (!preserveCurrent) {
        $("profile-info").textContent = "Loading Minecraft versions...";
      }
    }

    try {
      const resp = await invoke("fetch_versions");
      state.allVersions = resp.versions || [];
      state.isOnline = Boolean(resp.is_online);

      if (!state.isOnline) {
        $("account-badge").textContent = "Offline mode";
        if (state.allVersions.length === 0) {
          showProgress();
          setProgress(
            "Offline",
            0,
            "No internet connection and no locally installed versions found."
          );
        }
      }

      applyVersionFilters(preserveCurrent);
    } catch (err) {
      showProgress();
      setProgress("Failed", 0, `Could not load versions: ${err}`);
    }
  }

  function applyVersionFilters(preserveCurrent) {
    const showRel = $("cb-releases").checked;
    const showSnap = $("cb-snapshots").checked;
    const showOld = $("cb-old").checked;

    const prevKey =
      preserveCurrent && state.selectedEntry
        ? entryKey(state.selectedEntry)
        : state.config && state.config.last_version
        ? `ver:${state.config.last_version}`
        : "";

    const filtered = state.allVersions.filter((v) => {
      if (v.is_modpack) return true;
      if (v.type === "release") return showRel;
      if (v.type === "snapshot") return showSnap;
      if (v.type === "old_beta" || v.type === "old_alpha") return showOld;
      return false;
    });
    state.filteredVersions = filtered;

    const select = $("version-select");
    select.innerHTML = "";

    if (filtered.length === 0) {
      const opt = document.createElement("option");
      opt.value = "";
      opt.textContent = "No versions match filters";
      select.appendChild(opt);
      state.selectedEntry = null;
      state.selectedKey = "";
      $("profile-info").textContent = "Enable at least one version filter below.";
      $("profile-info").classList.remove("warn");
      syncPlayControlsDisabled();
      return;
    }

    let chosen = null;
    for (const v of filtered) {
      const key = entryKey(v);
      const opt = document.createElement("option");
      opt.value = key;
      if (v.is_modpack) {
        const tag = v.status === "broken" ? " [Broken]" : "";
        opt.textContent = `[Pack] ${v.modpack_name} (${v.id} • ${v.loader_override})${tag}`;
      } else {
        const tag =
          v.status === "installed"
            ? "  [Installed]"
            : v.status === "broken"
            ? "  [Broken]"
            : "";
        opt.textContent = `${v.id}${tag}`;
      }
      select.appendChild(opt);
      if (key === prevKey) {
        chosen = v;
      }
    }

    if (!chosen) {
      chosen = !preserveCurrent
        ? filtered.find((v) => !v.is_modpack) || filtered[0]
        : filtered[0];
    }

    state.selectedEntry = chosen;
    state.selectedKey = entryKey(chosen);
    select.value = state.selectedKey;

    if (chosen.is_modpack) {
      $("loader-select").value = chosen.loader_override || "Vanilla";
    } else {
      $("loader-select").value = state.regularLoader || "Vanilla";
    }

    syncPlayControlsDisabled();
    syncPlayButtonLabel();
    updateProfileInfo();
    updateModsTargetBadge();
  }

  function getActiveSelection() {
    const entry = state.selectedEntry;
    if (!entry) return null;
    const loader = entry.is_modpack
      ? entry.loader_override || "Vanilla"
      : $("loader-select").value || "Vanilla";
    return {
      mcVersion: entry.id,
      loader,
      modpackKey: entry.is_modpack ? entry.modpack_key : "",
      isModpack: Boolean(entry.is_modpack),
    };
  }

  function getPrimaryActionLabel() {
    const entry = state.selectedEntry;
    if (!entry) return "Play";
    return entry.status === "installed" ? "Play" : "Install";
  }

  function setPlayButtonProgress(prefix, ratio) {
    state.playButtonProgressMode = true;
    state.playButtonProgressPrefix = prefix || "Installing";
    const btn = $("btn-play");
    const pct = Math.round(Math.max(0, Math.min(1, Number(ratio || 0))) * 100);
    btn.className = "btn btn-play btn-progress-active";
    btn.innerHTML = `<span class="btn-progress-fill" style="width: ${pct}%"></span><span class="btn-progress-label">${pct > 0 ? `${state.playButtonProgressPrefix} ${pct}%` : `${state.playButtonProgressPrefix}...`}</span>`;
  }

  function updatePlayButtonProgress(ratio) {
    const btn = $("btn-play");
    if (!btn.classList.contains("btn-progress-active")) return;
    const pct = Math.round(Math.max(0, Math.min(1, Number(ratio || 0))) * 100);
    const fill = btn.querySelector(".btn-progress-fill");
    const label = btn.querySelector(".btn-progress-label");
    if (fill) fill.style.width = `${pct}%`;
    if (label) {
      label.textContent = pct > 0
        ? `${state.playButtonProgressPrefix} ${pct}%`
        : `${state.playButtonProgressPrefix}...`;
    }
  }

  function clearPlayButtonProgress() {
    state.playButtonProgressMode = false;
    const btn = $("btn-play");
    btn.className = "btn btn-primary btn-play";
  }

  function syncPlayButtonLabel() {
    if (state.busy) return;
    clearPlayButtonProgress();
    $("btn-play").textContent = getPrimaryActionLabel();
  }

  async function updateProfileInfo() {
    const sel = getActiveSelection();
    if (!sel) {
      syncPlayButtonLabel();
      return;
    }
    const reqKey = state.selectedKey;
    try {
      const info = await invoke("get_profile_info", {
        mcVersion: sel.mcVersion,
        loader: sel.loader,
        modpackKey: sel.modpackKey,
      });
      if (state.selectedKey !== reqKey) return;
      if (state.selectedEntry && info.status) {
        state.selectedEntry.status = info.status;
        state.selectedEntry.installed = info.status === "installed";
      }
      const el = $("profile-info");
      if (info.status === "broken") {
        el.textContent = `${info.folder_display}  •  Broken (click Install or Repair to reinstall)`;
        el.classList.add("warn");
      } else {
        const verPart = info.resolved_version_id
          ? info.resolved_version_id
          : sel.loader === "Vanilla"
          ? "Not installed"
          : "Loader not installed";
        el.textContent = `${info.folder_display}  •  ${verPart}`;
        el.classList.remove("warn");
      }
      syncPlayButtonLabel();
      syncPlayControlsDisabled();
    } catch {
      // Ignore transient UI lookup errors
    }
  }

  async function persistPlaySelection() {
    if (!state.config) return;
    const sel = getActiveSelection();
    const lastVer =
      sel && !sel.isModpack ? sel.mcVersion : state.config.last_version || "";
    try {
      state.config = await invoke("update_play_selection", {
        lastVersion: lastVer,
        selectedLoader: state.regularLoader,
        showReleases: $("cb-releases").checked,
        showSnapshots: $("cb-snapshots").checked,
        showOldVersions: $("cb-old").checked,
      });
    } catch {
      // Non-fatal
    }
  }

  async function handleVersionChange() {
    const key = $("version-select").value;
    const found = state.filteredVersions.find((v) => entryKey(v) === key) || null;
    state.selectedEntry = found;
    state.selectedKey = key;

    if (found) {
      if (found.is_modpack) {
        $("loader-select").value = found.loader_override || "Vanilla";
      } else {
        $("loader-select").value = state.regularLoader || "Vanilla";
        await persistPlaySelection();
      }
    }
    syncPlayControlsDisabled();
    syncPlayButtonLabel();
    updateProfileInfo();
    updateModsTargetBadge();
    if (!state.busy) hideProgress();
  }

  async function handleLoaderChange() {
    if (state.selectedEntry && state.selectedEntry.is_modpack) return;
    state.regularLoader = $("loader-select").value || "Vanilla";
    await persistPlaySelection();
    await refreshVersions(true);
    if (!state.busy) hideProgress();
  }

  async function handleFiltersChange() {
    await persistPlaySelection();
    applyVersionFilters(true);
  }

  // ------------------------------------------------------------------
  // Play / Repair / Disable All Mods
  // ------------------------------------------------------------------
  function syncPlayControlsDisabled() {
    const hasSel = Boolean(state.selectedEntry);
    const isPack = Boolean(state.selectedEntry && state.selectedEntry.is_modpack);
    const busy = state.busy;

    $("version-select").disabled = busy;
    $("loader-select").disabled = busy || isPack;
    $("cb-releases").disabled = busy;
    $("cb-snapshots").disabled = busy;
    $("cb-old").disabled = busy;
    $("btn-open-skins").disabled = busy;
    $("btn-open-settings").disabled = busy;
    $("btn-logout").disabled = busy;
    $("btn-disable-mods").disabled = busy;
    const canDelete = Boolean(
      state.selectedEntry && state.selectedEntry.status !== "not_installed"
    );
    $("btn-play").disabled = busy || !hasSel;
    $("btn-repair").disabled = busy || !hasSel;
    $("btn-delete-version").disabled = busy || !canDelete;
  }

  function setPlayBusy(busy, buttonText = "", useProgressBar = false) {
    state.busy = busy;
    if (!busy) {
      clearPlayButtonProgress();
      $("btn-play").textContent = getPrimaryActionLabel();
    } else if (useProgressBar) {
      setPlayButtonProgress(buttonText || "Installing", 0.02);
    } else {
      clearPlayButtonProgress();
      $("btn-play").textContent = buttonText || "Launching...";
    }
    syncPlayControlsDisabled();
  }

  function handlePlay(withoutMods) {
    if (state.busy) return;
    const sel = getActiveSelection();
    if (!sel) {
      showProgress();
      setProgress("Failed", 0, "Please select a valid Minecraft version.");
      return;
    }
    executeLaunch(sel, withoutMods);
  }

  async function executeLaunch(sel, withoutMods) {
    if (state.busy) return;
    state.lastLaunchCtx = { ...sel };

    const entry = state.selectedEntry;
    const isInstalled = Boolean(entry && entry.status === "installed");
    state.wasDownloading = !isInstalled;

    if (isInstalled) {
      setPlayBusy(true, "Launching...", false);
      hideProgress();
    } else {
      setPlayBusy(true, "Installing", true);
      const label =
        sel.loader !== "Vanilla" ? `${sel.mcVersion} (${sel.loader})` : sel.mcVersion;
      showProgress();
      setProgress(`Installing Minecraft ${label}...`, 0.02, "");
    }

    try {
      await invoke("launch_game", {
        mcVersion: sel.mcVersion,
        loader: sel.loader,
        modpackKey: sel.modpackKey,
        withoutMods: Boolean(withoutMods),
      });
    } catch (err) {
      state.wasDownloading = false;
      setPlayBusy(false);
      showProgress();
      setProgress("Failed", 0, String(err));
    }
  }

  async function handleRepair() {
    if (state.busy) return;
    const sel = getActiveSelection();
    if (!sel) return;

    state.wasDownloading = true;
    setPlayBusy(true, "Repairing", true);
    showProgress();
    setProgress(`Repairing ${sel.mcVersion} (${sel.loader})...`, 0.02, "");

    try {
      await invoke("repair_profile_cmd", {
        mcVersion: sel.mcVersion,
        loader: sel.loader,
        modpackKey: sel.modpackKey,
      });
    } catch (err) {
      state.wasDownloading = false;
      setPlayBusy(false);
      showProgress();
      setProgress("Failed", 0, String(err));
    }
  }

  function handleDeleteVersionPrompt() {
    if (state.busy) return;
    const sel = getActiveSelection();
    const entry = state.selectedEntry;
    if (!sel || !entry || entry.status === "not_installed") return;

    const label = sel.isModpack
      ? entry.modpack_name
      : `${sel.mcVersion} (${sel.loader})`;
    const body = sel.isModpack
      ? `This will permanently delete the modpack "${entry.modpack_name}" and its instance folder.`
      : `This will delete the installed version files for ${label}. Your worlds and saves will not be removed.`;

    openConfirmDialog(
      `Delete ${label}?`,
      body,
      "Delete version",
      async () => {
        try {
          setPlayBusy(true, "Deleting...", false);
          const removedLabel = await invoke("delete_version_cmd", {
            mcVersion: sel.mcVersion,
            loader: sel.loader,
            modpackKey: sel.modpackKey,
          });
          setPlayBusy(false);
          await refreshVersions(true);
          showProgress();
          setProgress(`Deleted ${removedLabel}.`, 1.0, "");
          scheduleHideProgress(1600);
        } catch (err) {
          setPlayBusy(false);
          showProgress();
          setProgress("Failed", 0, `Could not delete version: ${err}`);
        }
      }
    );
  }

  function handleDisableAllModsPrompt() {
    if (state.busy) return;
    const sel = getActiveSelection();
    if (!sel) return;

    const label = sel.isModpack
      ? state.selectedEntry.modpack_name
      : `${sel.mcVersion} (${sel.loader})`;

    openConfirmDialog(
      `Disable all mods in ${label}?`,
      "Every .jar file in this profile's mods folder will be renamed to .jar.disabled. You can re-enable them later by removing .disabled.",
      "Disable all mods",
      async () => {
        try {
          const count = await invoke("disable_all_mods_cmd", {
            mcVersion: sel.mcVersion,
            loader: sel.loader,
            modpackKey: sel.modpackKey,
          });
          showProgress();
          setProgress(
            `Disabled ${count} mod${count === 1 ? "" : "s"} in ${label}.`,
            1.0,
            ""
          );
          scheduleHideProgress(1800);
        } catch (err) {
          showProgress();
          setProgress("Failed", 0, `Could not disable mods: ${err}`);
        }
      }
    );
  }

  function switchMainTab(tab) {
    document.querySelectorAll(".nav-tab").forEach((b) => {
      b.classList.toggle("active", b.dataset.tab === tab);
    });
    $("tab-play").classList.toggle("hidden", tab !== "play");
    $("tab-mods").classList.toggle("hidden", tab !== "mods");
    $("tab-friends").classList.toggle("hidden", tab !== "friends");
    if (tab === "mods") {
      updateModsTargetBadge();
      if (modsState.subtab === "installed") {
        refreshInstalledMods();
      } else if (modsState.projects.length === 0) {
        searchModsCatalog();
      }
    }
    if (tab === "friends") {
      syncTunnelStatusFromBackend().then(() => {
        if (!friendsState.running && !friendsState.connecting && !$("friends-port-input").value.trim()) {
          detectLanPort(true);
        }
      });
    }
  }

  async function handleLogout() {
    if (state.busy) return;
    hideProgress();
    await invoke("logout").catch(() => {});
    state.session = null;
    setLoginChecking(false);
  }

  async function openFolder(kind) {
    const sel = getActiveSelection();
    try {
      await invoke("open_folder", {
        kind,
        mcVersion: sel ? sel.mcVersion : null,
        loader: sel ? sel.loader : null,
        modpackKey: sel ? sel.modpackKey : null,
      });
    } catch (err) {
      showProgress();
      setProgress("Failed", 0, `Unable to open folder: ${err}`);
    }
  }

  // ------------------------------------------------------------------
  // Confirm & Crash Diagnostics Overlays
  // ------------------------------------------------------------------
  function openConfirmDialog(heading, body, confirmText, onConfirm) {
    state.confirmCallback = onConfirm;
    $("confirm-heading").textContent = heading;
    $("confirm-body").textContent = body;
    $("btn-confirm-ok").textContent = confirmText;
    $("confirm-overlay").classList.remove("hidden");
  }

  function closeConfirmDialog() {
    state.confirmCallback = null;
    $("confirm-overlay").classList.add("hidden");
  }

  function openCrashDialog(analysis) {
    state.currentCrash = analysis;
    $("crash-category").textContent = analysis.category || "Minecraft Launch Error";
    $("crash-exit-code").textContent =
      analysis.exit_code !== null && analysis.exit_code !== undefined
        ? `Exit code: ${analysis.exit_code}`
        : "";
    $("crash-summary").textContent = analysis.summary || "";
    $("crash-feedback").textContent = "";

    const lines = [];
    if (analysis.suggestions && analysis.suggestions.length > 0) {
      lines.push("Suggested fixes:");
      for (const s of analysis.suggestions) lines.push(`• ${s}`);
      lines.push("");
    }
    if (analysis.details && analysis.details.length > 0) {
      lines.push("Relevant log lines:");
      for (const d of analysis.details) lines.push(d);
    } else {
      lines.push("No specific error signature matched. Click 'Open log' to inspect full output.");
    }
    $("crash-details").value = lines.join("\n");

    $("btn-crash-open-log").disabled = !analysis.log_path;
    $("btn-crash-open-report").disabled = !analysis.crash_report_path;

    const canNoMods = Boolean(
      state.lastLaunchCtx &&
        state.lastLaunchCtx.loader &&
        state.lastLaunchCtx.loader.toLowerCase() !== "vanilla"
    );
    $("btn-crash-no-mods").classList.toggle("hidden", !canNoMods);
    $("crash-overlay").classList.remove("hidden");
  }

  function closeCrashDialog() {
    $("crash-overlay").classList.add("hidden");
  }

  async function handleCrashOpenLog() {
    if (!state.currentCrash || !state.currentCrash.log_path) return;
    try {
      await invoke("open_file_path", { path: state.currentCrash.log_path });
    } catch (err) {
      $("crash-feedback").textContent = `Unable to open log: ${err}`;
    }
  }

  async function handleCrashOpenReport() {
    if (!state.currentCrash || !state.currentCrash.crash_report_path) return;
    try {
      await invoke("open_file_path", { path: state.currentCrash.crash_report_path });
    } catch (err) {
      $("crash-feedback").textContent = `Unable to open crash report: ${err}`;
    }
  }

  async function handleCrashCopyLog() {
    if (!state.currentCrash) return;
    let text = "";
    if (state.currentCrash.log_path) {
      try {
        text = await invoke("read_text_file_tail", {
          path: state.currentCrash.log_path,
          maxBytes: 40000,
        });
      } catch {
        text = "";
      }
    }
    if (!text) {
      text = `${state.currentCrash.category}\n${state.currentCrash.summary}\n${$("crash-details").value}`;
    }
    try {
      await navigator.clipboard.writeText(text);
      $("btn-crash-copy-log").textContent = "Copied!";
      $("crash-feedback").textContent = "Log copied to clipboard.";
      setTimeout(() => {
        $("btn-crash-copy-log").textContent = "Copy log";
      }, 1500);
    } catch (err) {
      $("crash-feedback").textContent = `Clipboard error: ${err}`;
    }
  }

  // ------------------------------------------------------------------
  // Settings Overlay Logic
  // ------------------------------------------------------------------
  function applyThemeUI(theme) {
    const raw = String(theme || "dark").toLowerCase();
    const norm =
      raw === "transparent" ? "transparent" : raw === "crimson" ? "crimson" : "dark";
    state.theme = norm;
    if (norm === "dark") {
      document.documentElement.removeAttribute("data-theme");
    } else {
      document.documentElement.setAttribute("data-theme", norm);
    }
    const darkBtn = $("btn-theme-dark");
    const crimsonBtn = $("btn-theme-crimson");
    const transBtn = $("btn-theme-transparent");
    if (darkBtn) darkBtn.classList.toggle("active", norm === "dark");
    if (crimsonBtn) crimsonBtn.classList.toggle("active", norm === "crimson");
    if (transBtn) transBtn.classList.toggle("active", norm === "transparent");
  }

  async function handleSelectTheme(theme) {
    applyThemeUI(theme);
    try {
      const saved = await invoke("set_theme_cmd", { theme: state.theme });
      if (state.config) {
        state.config.theme = saved;
      }
    } catch {
      // Visual CSS fallback remains active even if OS window effect is unavailable
    }
  }

  function updateRamSliderFill(slider) {
    const min = Number(slider.min) || 1024;
    const max = Number(slider.max) || 2048;
    const val = Number(slider.value) || min;
    const pct = max > min ? ((val - min) / (max - min)) * 100 : 100;
    slider.style.setProperty("--pct", `${Math.max(0, Math.min(100, pct))}%`);
  }

  function openSettings() {
    if (!state.config || state.busy) return;
    const step = 512;
    const minRam = 1024;
    const maxRam = Math.max(2048, Math.floor(state.systemRamMb / step) * step);
    const rawRam = Number(state.config.ram_mb || 4096);
    const snappedRam = Math.round(rawRam / step) * step;
    const curRam = Math.min(maxRam, Math.max(minRam, snappedRam));

    const slider = $("set-ram-slider");
    slider.min = String(minRam);
    slider.step = String(step);
    slider.max = String(maxRam);
    slider.value = String(curRam);
    updateRamSliderFill(slider);
    $("set-ram-val").textContent = `${curRam} MB (${(curRam / 1024).toFixed(1)} GB)`;

    $("set-game-dir").value = state.config.game_dir || state.defaultGameDir;
    $("set-java-path").value = state.config.java_custom_path || "";
    $("set-cf-key").value = state.config.curseforge_api_key || "";
    $("cb-set-allow-server").checked = Boolean(state.config.ai_allow_test_server && state.config.ai_eula_accepted);
    $("cb-set-deep-check").checked = Boolean(state.config.ai_deep_check);
    $("set-ai-max-iters").value = String(Math.max(1, Math.min(8, Number(state.config.ai_max_repair_iters || 5))));

    applyThemeUI(state.config.theme || state.theme || "dark");
    applySnowUI(state.config.snow_enabled !== false);
    setSettingsJavaMode(state.config.java_mode === "custom" ? "custom" : "auto");
    setJavaStatus("", "");

    $("settings-overlay").classList.remove("hidden");
  }

  function closeSettings() {
    $("settings-overlay").classList.add("hidden");
  }

  function setSettingsJavaMode(mode) {
    state.settingsJavaMode = mode;
    const isCustom = mode === "custom";
    $("btn-java-auto").classList.toggle("active", !isCustom);
    $("btn-java-custom").classList.toggle("active", isCustom);
    $("set-java-path").disabled = !isCustom;
    $("btn-browse-java").disabled = !isCustom;
    setJavaStatus("", "");
  }

  function setJavaStatus(text, kind) {
    const el = $("set-java-status");
    el.textContent = text || "";
    el.className = "java-status mb-8" + (kind ? ` ${kind}` : "");
  }

  async function handleTestJava() {
    const btn = $("btn-test-java");
    btn.disabled = true;
    btn.textContent = "Testing...";
    setJavaStatus("Checking Java version...", "");

    try {
      const res = await invoke("test_java", {
        gameDir: $("set-game-dir").value.trim() || state.defaultGameDir,
        javaMode: state.settingsJavaMode,
        customPath: $("set-java-path").value.trim(),
      });
      setJavaStatus(res.message, res.ok ? "ok" : "err");
    } catch (err) {
      setJavaStatus(String(err), "err");
    } finally {
      btn.disabled = false;
      btn.textContent = "Test Java";
    }
  }

  async function handleSaveSettings() {
    const oldDir = state.config ? state.config.game_dir : "";
    try {
      const rawIters = parseInt($("set-ai-max-iters").value, 10);
      const maxIters = Number.isFinite(rawIters) ? Math.max(1, Math.min(8, rawIters)) : 5;
      const updated = await invoke("save_settings", {
        ramMb: Number($("set-ram-slider").value),
        gameDir: $("set-game-dir").value.trim(),
        javaMode: state.settingsJavaMode,
        javaCustomPath: $("set-java-path").value.trim(),
        curseforgeApiKey: $("set-cf-key").value.trim(),
        aiMaxRepairIters: maxIters,
        aiAllowTestServer: Boolean($("cb-set-allow-server").checked),
        aiDeepCheck: Boolean($("cb-set-deep-check").checked),
        aiServerRamMb: null,
        theme: state.theme,
        snowEnabled: state.snowEnabled,
      });
      state.config = updated;
      syncPlayControlsFromConfig();
      closeSettings();
      if (oldDir !== updated.game_dir) {
        refreshVersions(false);
      }
    } catch (err) {
      setJavaStatus(String(err), "err");
    }
  }

  window.addEventListener("DOMContentLoaded", init);
})();
