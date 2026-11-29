export function captionMessages(
  canBackground: boolean | undefined, problem: string | null, sessionNotice: string | null | undefined,
) {
  return {
    focusHint: canBackground === false ? "On this desktop, captions only run while this window has focus." : null,
    alert: problem ?? sessionNotice,
  };
}
