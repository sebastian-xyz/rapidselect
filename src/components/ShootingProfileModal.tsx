import { useCallback, useEffect, useId, useState } from "react";
import { ArrowRight, Building2, Mountain, UserRound, X } from "lucide-react";
import { useGalleryStore } from "../store/useGalleryStore";
import { useSeriesStore } from "../store/useSeriesStore";
import { useT } from "../i18n";
import type { ShootingProfile } from "../types/gallery";
import { isInteractiveKeyboardTarget } from "../utils/keyboard";
import { ModalFrame } from "./ModalFrame";

const CARDS: {
  id: ShootingProfile;
  keyHint: string;
  icon: typeof Mountain;
  titleKey: "seriesProfileLandscape" | "seriesProfilePortrait" | "seriesProfileStreet";
  descKey: "seriesProfileLandscapeDesc" | "seriesProfilePortraitDesc" | "seriesProfileStreetDesc";
}[] = [
  {
    id: "landscape",
    keyHint: "1",
    icon: Mountain,
    titleKey: "seriesProfileLandscape",
    descKey: "seriesProfileLandscapeDesc",
  },
  {
    id: "portrait",
    keyHint: "2",
    icon: UserRound,
    titleKey: "seriesProfilePortrait",
    descKey: "seriesProfilePortraitDesc",
  },
  {
    id: "street",
    keyHint: "3",
    icon: Building2,
    titleKey: "seriesProfileStreet",
    descKey: "seriesProfileStreetDesc",
  },
];

export function ShootingProfileModal() {
  const t = useT();
  const idPrefix = useId();
  const headingId = `${idPrefix}-title`;
  const descId = `${idPrefix}-desc`;
  const saveSettings = useGalleryStore((s) => s.saveSettings);
  const clearSessionConfig = useSeriesStore((s) => s.clearSessionConfig);
  const [selected, setSelected] = useState<ShootingProfile>("general");
  const [saving, setSaving] = useState(false);

  const finish = useCallback(
    async (profile: ShootingProfile) => {
      if (saving) return;
      setSaving(true);
      try {
        await saveSettings({
          shootingProfile: profile,
          seriesOverrides: {},
          shootingProfileAsked: true,
        });
        clearSessionConfig(useGalleryStore.getState().settings);
      } finally {
        setSaving(false);
      }
    },
    [clearSessionConfig, saveSettings, saving],
  );

  useEffect(() => {
    const onKeyDown = (e: KeyboardEvent) => {
      if (e.key === "1") {
        e.preventDefault();
        setSelected("landscape");
      } else if (e.key === "2") {
        e.preventDefault();
        setSelected("portrait");
      } else if (e.key === "3") {
        e.preventDefault();
        setSelected("street");
      } else if (e.key === "Enter" && !isInteractiveKeyboardTarget(e.target)) {
        e.preventDefault();
        e.stopPropagation();
        void finish(selected);
      }
    };
    window.addEventListener("keydown", onKeyDown, true);
    return () => window.removeEventListener("keydown", onKeyDown, true);
  }, [finish, selected]);

  return (
    <ModalFrame
      labelledBy={headingId}
      describedBy={descId}
      onClose={() => void finish("general")}
      disableBackdropClose={true}
      disableEscape={saving}
      backdropClassName="fixed inset-0 z-50 bg-black/75 backdrop-blur-xs flex items-center justify-center p-4"
      className="w-full max-w-xl rounded-2xl bg-[var(--ui-panel)] border border-[var(--ui-border)] shadow-2xl overflow-hidden text-sm text-[var(--ui-text)]"
    >
      <div className="px-6 pt-5 pb-3 flex items-start justify-between gap-3">
        <div>
          <h2 id={headingId} className="text-base font-semibold text-[var(--ui-text)]">
            {t("seriesWelcomeTitle")}
          </h2>
          <p id={descId} className="text-xs text-[var(--ui-text-muted)] mt-1 leading-relaxed">
            {t("seriesWelcomeSubtitle")}
          </p>
        </div>
        <button
          type="button"
          disabled={saving}
          onClick={() => void finish("general")}
          title={t("close")}
          aria-label={t("close")}
          className="p-1 rounded hover:bg-[var(--ui-control)] text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] disabled:opacity-50 cursor-pointer shrink-0"
        >
          <X className="w-4 h-4" />
        </button>
      </div>

      <div className="px-6 py-3 grid grid-cols-1 sm:grid-cols-3 gap-3">
        {CARDS.map((card) => {
          const Icon = card.icon;
          const active = selected === card.id;
          return (
            <button
              key={card.id}
              type="button"
              aria-pressed={active}
              onClick={() => setSelected(card.id)}
              onDoubleClick={() => void finish(card.id)}
              className={`relative flex flex-col items-start gap-2 p-4 rounded-xl border text-left transition-all cursor-pointer ${
                active
                  ? "bg-teal-500/15 border-teal-500 ring-1 ring-teal-500/40"
                  : "bg-[var(--ui-input)]/70 border-[var(--ui-border)] hover:border-teal-500/50 hover:bg-[var(--ui-control)]"
              }`}
            >
              <div className="w-full flex items-center justify-between">
                <div
                  className={`p-2 rounded-lg ${
                    active ? "bg-teal-500/25 text-teal-400" : "bg-[var(--ui-control)] text-[var(--ui-text-muted)]"
                  }`}
                >
                  <Icon className="w-5 h-5" />
                </div>
                <span className="px-1.5 py-0.5 rounded bg-[var(--ui-bar-sub)] border border-[var(--ui-border)] text-[10px] font-mono text-[var(--ui-text-muted)]">
                  {card.keyHint}
                </span>
              </div>
              <div className="font-semibold text-xs text-[var(--ui-text)] mt-1">
                {t(card.titleKey)}
              </div>
              <div className="text-[11px] text-[var(--ui-text-muted)] leading-snug">
                {t(card.descKey)}
              </div>
            </button>
          );
        })}
      </div>

      <div className="px-6 py-4 mt-1 border-t border-[var(--ui-border)] bg-[var(--ui-panel-footer)] flex items-center justify-between gap-3">
        <button
          type="button"
          disabled={saving}
          onClick={() => void finish("general")}
          className="text-xs text-[var(--ui-text-muted)] hover:text-[var(--ui-text)] hover:underline cursor-pointer"
        >
          {t("seriesWelcomeMixed")}
        </button>
        <button
          type="button"
          disabled={saving}
          onClick={() => void finish(selected)}
          className="inline-flex items-center gap-1.5 px-4 py-2 rounded-lg bg-emerald-600 hover:bg-emerald-500 disabled:opacity-60 text-white text-xs font-medium cursor-pointer"
        >
          <span>{t("seriesWelcomeContinue")}</span>
          <ArrowRight className="w-3.5 h-3.5" />
        </button>
      </div>
    </ModalFrame>
  );
}
