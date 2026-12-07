import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { stripTypeScriptTypes } from "node:module";
import { test } from "node:test";
import { runInNewContext } from "node:vm";

const source = readFileSync(
  new URL(import.meta.resolve("@astrojs/starlight/components/MobileMenuToggle.astro")),
  "utf8",
).match(/<script>([\s\S]+?)<\/script>/)[1];

function menu_fixture() {
  class element {
    attributes = new Map();
    listeners = new Map();
    focused = false;
    getAttribute(name) { return this.attributes.get(name) ?? null; }
    setAttribute(name, value) { this.attributes.set(name, value); }
    toggleAttribute(name, enabled) {
      if (enabled) this.attributes.set(name, "");
      else this.attributes.delete(name);
    }
    addEventListener(name, handler) { this.listeners.set(name, handler); }
    focus() { this.focused = true; }
    querySelector() { return button; }
    closest() { return nav; }
  }
  const button = new element();
  button.setAttribute("aria-expanded", "false");
  const nav = new element();
  const body = new element();
  const content = [new element(), new element()];
  let resize;
  runInNewContext(stripTypeScriptTypes(source), {
    HTMLElement: element,
    document: { body, querySelectorAll: () => content },
    matchMedia: () => ({ addEventListener: (_, handler) => { resize = handler; } }),
    customElements: { define: (_, component) => { new component(); } },
  });
  return {
    button,
    click: () => button.listeners.get("click")(),
    escape: () => nav.listeners.get("keyup")({ code: "Escape" }),
    resize: () => resize(),
    assert_expanded(expanded) {
      assert.equal(button.getAttribute("aria-expanded"), String(expanded));
      assert.equal(body.attributes.has("data-mobile-menu-expanded"), expanded);
      for (const region of content) assert.equal(region.attributes.has("inert"), expanded);
    },
  };
}

test("the menu button announces opening and closing with the visible menu", () => {
  const menu = menu_fixture();
  menu.assert_expanded(false);
  menu.click();
  menu.assert_expanded(true);
  menu.click();
  menu.assert_expanded(false);
});

test("Escape closes the menu and restores focus to its button", () => {
  const menu = menu_fixture();
  menu.click();
  menu.assert_expanded(true);
  menu.escape();
  menu.assert_expanded(false);
  assert.equal(menu.button.focused, true);
});

test("a breakpoint change clears the menu state before it opens again", () => {
  const menu = menu_fixture();
  menu.click();
  menu.assert_expanded(true);
  menu.resize();
  menu.assert_expanded(false);
  menu.click();
  menu.assert_expanded(true);
});
