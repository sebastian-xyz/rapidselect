const INTERACTIVE_ROLES = new Set([
  "button",
  "link",
  "option",
  "menuitem",
  "menuitemcheckbox",
  "menuitemradio",
  "combobox",
  "listbox",
  "tab",
  "switch",
  "checkbox",
  "radio",
  "slider",
]);

export function isFormControlTarget(target: EventTarget | null): boolean {
  const element = target as HTMLElement | null;
  if (!element) return false;

  return (
    element.tagName === "INPUT" ||
    element.tagName === "TEXTAREA" ||
    element.tagName === "SELECT" ||
    element.isContentEditable
  );
}

export function isInteractiveKeyboardTarget(target: EventTarget | null): boolean {
  const element = target as HTMLElement | null;
  if (!element) return false;

  if (
    isFormControlTarget(element) ||
    element.tagName === "BUTTON" ||
    element.tagName === "A" ||
    element.tagName === "SUMMARY"
  ) {
    return true;
  }

  const role = element.getAttribute?.("role")?.toLowerCase();
  if (role && INTERACTIVE_ROLES.has(role)) {
    return true;
  }

  if (element.closest) {
    return Boolean(
      element.closest(
        "button, a[href], input, textarea, select, summary, [contenteditable='true'], [role='button'], [role='option'], [role='menuitem'], [role='listbox'], [role='combobox'], [role='tab'], [role='switch'], [role='checkbox'], [role='radio'], [role='slider']",
      ),
    );
  }

  return false;
}

export function isInteractiveKeyboardTargetWithin(
  target: EventTarget | null,
  container: HTMLElement | null,
): boolean {
  return (
    container !== null &&
    isInteractiveKeyboardTarget(target) &&
    container.contains(target as Node)
  );
}
