import { describe, expect, it } from "vitest";
import {
  isFormControlTarget,
  isInteractiveKeyboardTarget,
  isInteractiveKeyboardTargetWithin,
} from "./keyboard";

function target(
  tagName: string,
  options: {
    isContentEditable?: boolean;
    role?: string;
    closestMatch?: boolean;
  } = {},
): EventTarget {
  return {
    tagName,
    isContentEditable: options.isContentEditable ?? false,
    getAttribute: (name: string) => (name === "role" ? options.role ?? null : null),
    closest: () => (options.closestMatch ? ({} as Element) : null),
  } as unknown as EventTarget;
}

describe("isFormControlTarget", () => {
  it("matches native form inputs and contentEditable elements", () => {
    for (const tagName of ["INPUT", "TEXTAREA", "SELECT"]) {
      expect(isFormControlTarget(target(tagName))).toBe(true);
    }
    expect(isFormControlTarget(target("DIV", { isContentEditable: true }))).toBe(true);
  });

  it("ignores buttons, links, summary, roles, and non-editable elements", () => {
    for (const tagName of ["BUTTON", "A", "SUMMARY", "DIV", "SPAN"]) {
      expect(isFormControlTarget(target(tagName))).toBe(false);
    }
    expect(isFormControlTarget(target("DIV", { role: "button" }))).toBe(false);
    expect(isFormControlTarget(target("DIV", { role: "combobox" }))).toBe(false);
    expect(isFormControlTarget(null)).toBe(false);
  });
});

describe("isInteractiveKeyboardTarget", () => {
  it("keeps native Enter behavior on interactive controls", () => {
    for (const tagName of ["BUTTON", "INPUT", "TEXTAREA", "SELECT", "A", "SUMMARY"]) {
      expect(isInteractiveKeyboardTarget(target(tagName))).toBe(true);
    }
    expect(isInteractiveKeyboardTarget(target("DIV", { isContentEditable: true }))).toBe(true);
  });

  it("recognizes ARIA interactive roles case-insensitively", () => {
    for (const role of [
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
      "OPTION",
      "MenuItem",
    ]) {
      expect(isInteractiveKeyboardTarget(target("DIV", { role }))).toBe(true);
    }
  });

  it("recognizes descendants nested inside interactive ancestors via closest()", () => {
    expect(isInteractiveKeyboardTarget(target("SPAN", { closestMatch: true }))).toBe(true);
    expect(isInteractiveKeyboardTarget(target("SVG", { closestMatch: true }))).toBe(true);
  });

  it("allows the dialog default action from a non-interactive background", () => {
    expect(isInteractiveKeyboardTarget(target("DIV"))).toBe(false);
    expect(isInteractiveKeyboardTarget(target("DIV", { role: "dialog" }))).toBe(false);
    expect(isInteractiveKeyboardTarget(target("DIV", { role: "presentation" }))).toBe(false);
    expect(isInteractiveKeyboardTarget(null)).toBe(false);
  });
});

describe("isInteractiveKeyboardTargetWithin", () => {
  it("exempts only interactive controls inside the active dialog", () => {
    const inside = target("BUTTON");
    const insideRole = target("DIV", { role: "option" });
    const outside = target("BUTTON");
    const container = {
      contains: (candidate: Node) =>
        candidate === (inside as unknown as Node) ||
        candidate === (insideRole as unknown as Node),
    } as unknown as HTMLElement;

    expect(isInteractiveKeyboardTargetWithin(inside, container)).toBe(true);
    expect(isInteractiveKeyboardTargetWithin(insideRole, container)).toBe(true);
    expect(isInteractiveKeyboardTargetWithin(outside, container)).toBe(false);
    expect(isInteractiveKeyboardTargetWithin(inside, null)).toBe(false);
  });

  it("does not exempt non-interactive dialog content", () => {
    const container = { contains: () => true } as unknown as HTMLElement;
    expect(isInteractiveKeyboardTargetWithin(target("DIV"), container)).toBe(false);
    expect(isInteractiveKeyboardTargetWithin(target("DIV", { role: "region" }), container)).toBe(
      false,
    );
  });
});
