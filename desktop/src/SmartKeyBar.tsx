// Smart key bar — the strip above the on-screen keyboard giving access to keys
// Android's soft keyboard doesn't surface. Redesign (after Termius/Termux/
// ConnectBot research): TWO fixed rows, buttons stretch to full width so they
// are large tap targets, and — crucially — NO horizontal scroll. Horizontal
// scroll fights Android's edge-swipe gesture (swiping past the scrollbar end
// switches apps), which Termius avoids by keeping everything on one screen.
//
//   Row 1:  Esc  Ctrl  Alt  Tab  Fn  ⋯  ⌨
//   Row 2:  ⌃C   ←    ↑    ↓    →   ↵
//   Fn  → reveals F1–F12 (two rows of 6) in a panel above (e.g. F10 quits htop).
//   ⋯   → reveals the long tail (Home/End, PgUp/PgDn, Ins/Del, symbols, paste).
//   ⌨   → show/hide the soft keyboard (focus/blur the terminal).
//
// Ctrl/Alt are STICKY modifiers: tap to arm, the next key includes them, then
// they auto-disarm. Every button fires on pointer-DOWN and preventDefault()s so
// it never steals focus from the terminal textarea — that keeps the on-screen
// keyboard up while you use the bar (tapping a focus-stealing button would
// dismiss it). Output goes through `onSend` (active terminal send-bytes).

import { useEffect, useRef, useState } from "react";
import { useTranslation } from "react-i18next";
import { readClipboard } from "./clipboard";
import {
  listSnippets,
  listCategories,
  onSnippetsChanged,
  type Snippet,
} from "./snippets";

interface Props {
  onSend: (bytes: string) => void;
  /** When no active terminal, hide. */
  visible: boolean;
}

type Mod = "ctrl" | "alt";

const ESC = "\x1b";
const ARROWS = { up: "\x1b[A", down: "\x1b[B", right: "\x1b[C", left: "\x1b[D" };

// xterm function-key sequences. F10 = ESC[21~ — the one that quits htop.
const FKEYS: [string, string][] = [
  ["F1", "\x1bOP"], ["F2", "\x1bOQ"], ["F3", "\x1bOR"], ["F4", "\x1bOS"],
  ["F5", "\x1b[15~"], ["F6", "\x1b[17~"], ["F7", "\x1b[18~"], ["F8", "\x1b[19~"],
  ["F9", "\x1b[20~"], ["F10", "\x1b[21~"], ["F11", "\x1b[23~"], ["F12", "\x1b[24~"],
];

const KEY =
  "flex-1 min-w-0 h-11 text-[15px] leading-none font-mono rounded-nx border bg-nx-panel border-nx-border text-nx-text active:bg-nx-bg-2 active:translate-y-px flex items-center justify-center";
const KEY_ARMED =
  "flex-1 min-w-0 h-11 text-[15px] leading-none font-mono rounded-nx border bg-[var(--nx-accent)]/15 border-nx-accent text-nx-accent flex items-center justify-center";

/** A bar key. Fires on pointer-down and preventDefault()s so it never steals
 *  focus from the terminal — the soft keyboard stays up while you tap. */
function Key({
  label,
  onTap,
  armed,
  title,
  repeat,
}: {
  label: React.ReactNode;
  onTap: () => void;
  armed?: boolean;
  title?: string;
  /** Hold-to-repeat (backspace, arrows): fire once, then auto-repeat while held. */
  repeat?: boolean;
}) {
  const timers = useRef<{ to?: number; iv?: number }>({});
  const stop = () => {
    if (timers.current.to) window.clearTimeout(timers.current.to);
    if (timers.current.iv) window.clearInterval(timers.current.iv);
    timers.current = {};
  };
  return (
    <button
      type="button"
      title={title}
      className={armed ? KEY_ARMED : KEY}
      onPointerDown={(e) => {
        e.preventDefault();
        onTap();
        if (!repeat) return;
        timers.current.to = window.setTimeout(() => {
          timers.current.iv = window.setInterval(onTap, 55);
        }, 380);
      }}
      onPointerUp={stop}
      onPointerLeave={stop}
      onPointerCancel={stop}
    >
      {label}
    </button>
  );
}

type PwState = {
  status: "idle" | "loading" | "locked" | "ready";
  items: { id: string; name: string }[];
};

export function SmartKeyBar({ onSend, visible }: Props) {
  const { t } = useTranslation();
  const [mods, setMods] = useState<Set<Mod>>(new Set());
  const [panel, setPanel] = useState<null | "fn" | "more" | "pw" | "snip" | "scroll">(null);
  const [pw, setPw] = useState<PwState>({ status: "idle", items: [] });
  const [snips, setSnips] = useState<Snippet[]>([]);
  const [cats, setCats] = useState<string[]>([]);
  // Active category filter in the quick panel ("all" = everything).
  const [snipCat, setSnipCat] = useState<string>("all");

  // Load snippets when the ⚡ panel opens and live-update on changes. The quick
  // panel is RUN-ONLY — creating/editing/deleting lives in the manager modal
  // (the FileCode2 button in the Sessions header), so we never mutate here.
  useEffect(() => {
    if (panel !== "snip") return;
    const refresh = () => {
      setSnips(listSnippets());
      setCats(listCategories());
    };
    refresh();
    return onSnippetsChanged(refresh);
  }, [panel]);

  function runSnippet(s: Snippet) {
    onSend(s.command + (s.autoRun ? "\r" : ""));
    setPanel(null);
  }

  // The "✱✱✱" panel lists hosts that have a password saved IN THE VAULT, so the
  // password is fetched and typed straight into the terminal — never shown,
  // never stored in plaintext. Load lazily when the panel opens; reset on close
  // so a re-open re-reads the vault (it may have been locked/unlocked since).
  useEffect(() => {
    if (panel !== "pw") {
      if (pw.status !== "idle") setPw({ status: "idle", items: [] });
      return;
    }
    if (pw.status !== "idle") return;
    setPw({ status: "loading", items: [] });
    (async () => {
      try {
        const [hosts, vault] = await Promise.all([
          import("./hosts"),
          import("./vault"),
        ]);
        const st = await vault.vaultStatus();
        if (!st.unlocked) {
          setPw({ status: "locked", items: [] });
          return;
        }
        const keys = new Set(await vault.vaultKeys());
        const all = await hosts.listHosts();
        const items = all
          .filter((h) => keys.has(vault.hostPasswordKey(h.id)))
          .map((h) => ({ id: h.id, name: h.name }));
        setPw({ status: "ready", items });
      } catch {
        setPw({ status: "ready", items: [] });
      }
    })();
  }, [panel]); // eslint-disable-line react-hooks/exhaustive-deps

  async function insertPassword(id: string) {
    try {
      const vault = await import("./vault");
      const secret = await vault.vaultGet(vault.hostPasswordKey(id));
      if (secret) onSend(secret);
    } catch {
      /* vault locked or key gone — ignore */
    }
    setPanel(null);
  }

  if (!visible) return null;

  function toggleMod(m: Mod) {
    setMods((prev) => {
      const next = new Set(prev);
      if (next.has(m)) next.delete(m);
      else next.add(m);
      return next;
    });
  }

  // Ctrl on an ASCII letter → control code; Alt → xterm ESC prefix.
  function emit(literal: string) {
    let out = literal;
    if (mods.has("ctrl") && /^[a-zA-Z]$/.test(literal)) {
      out = String.fromCharCode(literal.toLowerCase().charCodeAt(0) - 96);
    }
    if (mods.has("alt")) out = ESC + out;
    onSend(out);
    if (mods.size > 0) setMods(new Set());
  }

  // Raw escape sequences (arrows, F-keys, nav): no Ctrl translation, Alt still
  // prefixes if armed.
  function emitRaw(seq: string) {
    onSend(mods.has("alt") ? ESC + seq : seq);
    if (mods.size > 0) setMods(new Set());
  }

  async function paste() {
    const text = await readClipboard();
    if (text) onSend(text);
  }

  // Show/hide the soft keyboard by focusing/blurring the terminal's hidden
  // textarea. Because every key preventDefault()s, the textarea keeps focus
  // while the bar is used, so activeElement reliably tells us the current state.
  function toggleKeyboard() {
    const tas = Array.from(
      document.querySelectorAll<HTMLTextAreaElement>(".xterm-helper-textarea"),
    );
    // The visible terminal's textarea has a non-null offsetParent (not hidden).
    const ta = tas.find((t) => t.offsetParent !== null) ?? tas[0];
    if (!ta) return;
    // The terminal keeps inputmode="none" so the keyboard never auto-pops; flip
    // it to "text" + focus to bring the keyboard up, back to "none" + blur to
    // dismiss it.
    if (ta.inputMode === "none") {
      ta.inputMode = "text";
      ta.focus();
    } else {
      ta.inputMode = "none";
      ta.blur();
    }
  }

  const ctrlArmed = mods.has("ctrl");
  const altArmed = mods.has("alt");

  return (
    <div
      className="shrink-0 bg-nx-bg-2 border-t border-nx-border select-none"
      style={{ touchAction: "manipulation" }}
    >
      {/* Fn panel — F1–F12 in two rows of six. */}
      {panel === "fn" && (
        <div className="flex flex-col gap-1.5 px-2 pt-2 border-b border-nx-border">
          <div className="flex gap-1.5">
            {FKEYS.slice(0, 6).map(([label, seq]) => (
              <Key key={label} label={label} onTap={() => emitRaw(seq)} />
            ))}
          </div>
          <div className="flex gap-1.5 pb-2">
            {FKEYS.slice(6).map(([label, seq]) => (
              <Key key={label} label={label} onTap={() => emitRaw(seq)} />
            ))}
          </div>
        </div>
      )}

      {/* More panel — the long tail. */}
      {panel === "more" && (
        <div className="flex flex-col gap-1.5 px-2 pt-2 border-b border-nx-border">
          <div className="flex gap-1.5">
            <Key label="Home" onTap={() => emitRaw("\x1b[H")} />
            <Key label="End" onTap={() => emitRaw("\x1b[F")} />
            <Key label="PgUp" onTap={() => emitRaw("\x1b[5~")} />
            <Key label="PgDn" onTap={() => emitRaw("\x1b[6~")} />
            <Key label="Ins" onTap={() => emitRaw("\x1b[2~")} />
            <Key label="Del" onTap={() => emitRaw("\x1b[3~")} />
          </div>
          <div className="flex gap-1.5">
            <Key label="Alt" armed={altArmed} onTap={() => toggleMod("alt")} title={t("smartkey.alt_mod")} />
            <Key label="Tab" onTap={() => emitRaw("\t")} title={t("smartkey.tab_complete")} />
            <Key label="⌃D" onTap={() => onSend("\x04")} title="Ctrl+D" />
            <Key label="⌃Z" onTap={() => onSend("\x1a")} title="Ctrl+Z" />
            <Key label="⌃L" onTap={() => onSend("\x0c")} title="Ctrl+L (clear)" />
            <Key label="|" onTap={() => emit("|")} />
            <Key label="~" onTap={() => emit("~")} />
            <Key label="/" onTap={() => emit("/")} />
          </div>
          <div className="flex gap-1.5 pb-2">
            <Key label="-" onTap={() => emit("-")} />
            <Key label="`" onTap={() => emit("`")} />
            <Key label="*" onTap={() => emit("*")} />
            <Key label="&" onTap={() => emit("&")} />
            <Key label="$" onTap={() => emit("$")} />
            <Key label="Ctrl" armed={ctrlArmed} onTap={() => toggleMod("ctrl")} title={t("smartkey.ctrl_mod")} />
          </div>
        </div>
      )}

      {/* Passwords panel — saved-in-vault host passwords, typed on tap. */}
      {panel === "pw" && (
        <div className="flex flex-col gap-1.5 px-2 pt-2 pb-2 border-b border-nx-border max-h-[42vh] overflow-y-auto">
          {pw.status === "loading" && (
            <div className="px-1 py-2 text-[13px] text-nx-muted">{t("smartkey.loading")}</div>
          )}
          {pw.status === "locked" && (
            <div className="px-1 py-2 text-[13px] text-nx-muted">{t("smartkey.vault_locked")}</div>
          )}
          {pw.status === "ready" && pw.items.length === 0 && (
            <div className="px-1 py-2 text-[13px] text-nx-muted">{t("smartkey.no_passwords")}</div>
          )}
          {pw.status === "ready" &&
            pw.items.map((it) => (
              <button
                key={it.id}
                type="button"
                className="w-full h-11 px-3 flex items-center gap-2 text-left text-[14px] font-mono rounded-nx border bg-nx-panel border-nx-border text-nx-text active:bg-nx-bg-2"
                onPointerDown={(e) => {
                  e.preventDefault();
                  insertPassword(it.id);
                }}
              >
                <span className="text-nx-accent shrink-0">🔑</span>
                <span className="truncate">{it.name}</span>
              </button>
            ))}
        </div>
      )}

      {/* Snippets panel — saved commands, fired into the terminal on tap. */}
      {panel === "snip" && (
        <div className="flex flex-col gap-2 px-2 pt-2 pb-2 border-b border-nx-border max-h-[46vh] overflow-y-auto">
          {snips.length === 0 ? (
            <div className="px-1 py-2 text-[13px] text-nx-muted leading-relaxed">
              {t("smartkey.empty_before")}
              <span className="text-nx-soft">{t("smartkey.empty_link")}</span>{t("smartkey.empty_after")}
            </div>
          ) : (
            <>
              {/* RUN-ONLY tiles, two columns. Editing/deleting lives in the
                  manager modal — no destructive controls here to mis-tap. */}
              <div className="grid grid-cols-2 gap-1.5">
                {(snipCat === "all"
                  ? snips
                  : snips.filter((s) => s.category === snipCat)
                ).map((s) => (
                  <button
                    key={s.id}
                    type="button"
                    className="h-11 px-2.5 min-w-0 flex items-center gap-1.5 text-left text-[13px] font-mono rounded-nx border bg-nx-panel border-nx-border text-nx-text active:bg-nx-bg-2"
                    onPointerDown={(e) => {
                      e.preventDefault();
                      runSnippet(s);
                    }}
                  >
                    <span className="text-nx-accent shrink-0">{s.autoRun ? "⚡" : "›"}</span>
                    <span className="truncate">{s.name}</span>
                  </button>
                ))}
              </div>

              {/* Category FILTER (not management) — only when categories exist. */}
              {cats.length > 0 && (
                <div className="flex gap-1.5 flex-wrap pt-1.5 border-t border-nx-divider">
                  {["all", ...cats].map((c) => (
                    <button
                      key={c}
                      type="button"
                      onClick={() => setSnipCat(c)}
                      className={[
                        "h-9 px-3 text-[13px] font-mono rounded-full border active:bg-nx-bg-2",
                        snipCat === c
                          ? "border-nx-accent text-nx-accent bg-[rgba(0,255,149,0.10)]"
                          : "border-nx-border text-nx-muted",
                      ].join(" ")}
                    >
                      {c === "all" ? t("smartkey.cat_all") : c}
                    </button>
                  ))}
                </div>
              )}
            </>
          )}
        </div>
      )}

      {/* Scroll & agent-transcript panel — PgUp/PgDn + quick entry into
          tmux copy-mode, Claude Code transcript (Ctrl+O), Antigravity
          transcript (Esc Esc), and quick exit (q). */}
      {panel === "scroll" && (
        <div className="flex gap-1.5 px-2 py-2 border-b border-nx-border">
          <Key label="PgUp" repeat title={t("smartkey.pgup")} onTap={() => emitRaw("\x1b[5~")} />
          <Key label="PgDn" repeat title={t("smartkey.pgdn")} onTap={() => emitRaw("\x1b[6~")} />
          <Key label="TM" title={t("smartkey.tmux_scroll")} onTap={() => emitRaw("\x02[")} />
          <Key label="CC" title={t("smartkey.cc_transcript")} onTap={() => emitRaw("\x0f")} />
          <Key
            label="AG"
            title={t("smartkey.ag_transcript")}
            onTap={() => {
              emitRaw(ESC);
              window.setTimeout(() => onSend(ESC), 80);
            }}
          />
          <Key
            label="q"
            title={t("smartkey.scroll_exit")}
            onTap={() => {
              onSend("q");
              setPanel(null);
            }}
          />
        </div>
      )}

      {/* Row 1 — Esc, modifiers, panels, keyboard toggle. */}
      <div className="flex gap-1.5 px-2 pt-1.5">
        <Key label="Esc" onTap={() => emitRaw(ESC)} />
        <Key label="📋" title={t("smartkey.paste")} onTap={paste} />
        <Key
          label="⌫"
          title={t("smartkey.backspace")}
          repeat
          onTap={() => onSend("\x7f")}
        />
        <Key
          label="⚡"
          armed={panel === "snip"}
          title={t("smartkey.snippets_tip")}
          onTap={() => setPanel((p) => (p === "snip" ? null : "snip"))}
        />
        <Key
          label="⇕"
          armed={panel === "scroll"}
          title={t("smartkey.scroll_panel")}
          onTap={() => setPanel((p) => (p === "scroll" ? null : "scroll"))}
        />
        <Key
          label="Fn"
          armed={panel === "fn"}
          title={t("smartkey.fn_keys")}
          onTap={() => setPanel((p) => (p === "fn" ? null : "fn"))}
        />
        <Key
          label="⋯"
          armed={panel === "more"}
          title={t("smartkey.more_keys")}
          onTap={() => setPanel((p) => (p === "more" ? null : "more"))}
        />
        <Key label="⌨" title={t("smartkey.toggle_kbd")} onTap={toggleKeyboard} />
      </div>

      {/* Row 2 — passwords, Ctrl+C, arrows, Enter. */}
      <div className="flex gap-1.5 px-2 py-1.5">
        <Key
          label="✱✱✱"
          armed={panel === "pw"}
          title={t("smartkey.saved_passwords")}
          onTap={() => setPanel((p) => (p === "pw" ? null : "pw"))}
        />
        <Key label="⌃C" onTap={() => onSend("\x03")} title="Ctrl+C" />
        <Key label="←" repeat onTap={() => emitRaw(ARROWS.left)} />
        <Key label="↑" repeat onTap={() => emitRaw(ARROWS.up)} />
        <Key label="↓" repeat onTap={() => emitRaw(ARROWS.down)} />
        <Key label="→" repeat onTap={() => emitRaw(ARROWS.right)} />
        <Key label="↵" onTap={() => onSend("\r")} title="Enter" />
      </div>
    </div>
  );
}
