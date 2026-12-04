// Drive the release's keyboard handler so the case and the real keyboard share its bindings.
(() => {
  const desktop = matchMedia("(hover: hover) and (pointer: fine)");
  const buttons = new Map(Array.from(document.querySelectorAll(".handheld-case [data-key]"), button => [
    button.dataset.key.toLowerCase(), button,
  ]));
  const aliases = { arrowup: "w", arrowleft: "a", arrowdown: "s", arrowright: "d",
    z: "j", alt: "j", x: "k", control: "k" };
  const buttonFor = key => buttons.get(aliases[key] || key);
  const press = (button, down) => window.dispatchEvent(new KeyboardEvent(down ? "keydown" : "keyup", {
    key: button.dataset.key, cancelable: true,
  }));
  const activePointers = new Map();
  for (const button of buttons.values()) {
    button.addEventListener("pointerdown", event => {
      if (event.button !== 0) return;
      event.preventDefault();
      button.setPointerCapture(event.pointerId);
      activePointers.set(event.pointerId, button);
      press(button, true);
    });
    button.addEventListener("lostpointercapture", event => {
      if (activePointers.delete(event.pointerId)) press(button, false);
    });
    // Screen-reader and keyboard activation both produce a click without a pointer.
    button.addEventListener("click", event => {
      if (event.detail !== 0) return;
      press(button, true);
      setTimeout(() => press(button, false), 80);
    });
  }
  for (const type of ["keydown", "keyup"]) {
    document.addEventListener(type, event => {
      if (event.target.closest?.(".handheld-case button") && ["Enter", " "].includes(event.key)) {
        // Let the native focused button activate without also sending Start to the game.
        event.stopPropagation();
      }
    });
    window.addEventListener(type, event => {
      if (!desktop.matches) return;
      buttonFor(event.key.toLowerCase())?.toggleAttribute("data-held", type === "keydown");
    });
  }
  window.addEventListener("blur", () => {
    activePointers.clear();
    for (const button of buttons.values()) button.removeAttribute("data-held");
  });
})();
