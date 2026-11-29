import { invoke } from "@tauri-apps/api/core";
import { useCallback, useEffect, useRef, useState } from "react";
import { errorMessage } from "./inference";

export type Language = { code: string; name: string };
export type TranslationOffer = {
  modelId: number; model: string; name: string;
  provider: string; locality: "on_device"; languages: Language[];
};
export type TranslationSelection = { modelId: number; targetLanguage: string };
export type TranslationView = {
  text: string;
  latencyMs: number;
  receipt: {
    sourceLanguage: Language; targetLanguage: Language; model: string;
    locality: "on_device"; generationMs: number; outputTokensPerSecond: number;
  };
};

export function useTranslationOffers() {
  const [offers, setOffers] = useState<TranslationOffer[]>([]);
  const [problem, setProblem] = useState<string | null>(null);
  const [loading, setLoading] = useState(true);
  const revision = useRef(0);
  const refresh = useCallback(async () => {
    const id = ++revision.current;
    setLoading(true);
    try {
      const result = await invoke<TranslationOffer[]>("translation_offers");
      if (id !== revision.current) return;
      setOffers(result);
      setProblem(null);
    } catch (error) {
      if (id === revision.current) setProblem(errorMessage(error));
    } finally {
      if (id === revision.current) setLoading(false);
    }
  }, []);
  useEffect(() => {
    void refresh();
    return () => { ++revision.current; };
  }, [refresh]);
  return { offers, problem, loading, refresh };
}

export function TranslationProvider({ offers, modelId, disabled, size, onChange }: {
  offers: TranslationOffer[];
  modelId: number | null;
  disabled?: boolean;
  size?: number;
  onChange: (id: number) => void;
}) {
  return <label>Translation provider
    <select value={modelId ?? ""} disabled={disabled || offers.length === 0} size={size}
      onChange={(event) => onChange(Number(event.currentTarget.value))}>
      {!modelId && <option value="" disabled>{offers.length ? "Select a local model" : "No eligible local model"}</option>}
      {offers.map((offer) => <option key={offer.modelId} value={offer.modelId}>{offer.name}</option>)}
    </select>
  </label>;
}

export function LanguageOptions({ languages, exclude }: { languages: Language[]; exclude?: string }) {
  return <>{languages.filter(({ code }) => code !== exclude)
    .map(({ code, name }) => <option key={code} value={code}>{name}</option>)}</>;
}

export function indicatorVisible(indicator: HTMLElement | null) {
  if (!indicator || document.visibilityState !== "visible") return false;
  const { left, right, top, bottom, width, height } = indicator.getBoundingClientRect();
  const style = getComputedStyle(indicator);
  return width > 0 && height > 0 && left >= 0 && top >= 0 && right <= window.innerWidth
    && bottom <= window.innerHeight && style.visibility === "visible" && Number(style.opacity) > 0
    && indicator.contains(document.elementFromPoint(left + width / 2, top + height / 2));
}
