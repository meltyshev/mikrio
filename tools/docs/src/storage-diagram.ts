const reducedMotion = matchMedia("(prefers-reduced-motion: reduce)");

// Only one transfer runs at a time, even when switching modes.
let transfer: Animation | undefined;
reducedMotion.addEventListener("change", () => {
  if (reducedMotion.matches) {
    transfer?.finish();
  }
});

function getRoute(panel: HTMLElement, name: "client" | "storage") {
  const track = panel.querySelector<HTMLElement>('[data-route="' + name + '"]');
  const label = track?.querySelector(".route-label");
  const packet = track?.querySelector<HTMLElement>(".transfer");
  if (!track || !label || !packet) {
    return;
  }

  return {
    set(text: string, direction: "left" | "right") {
      label.textContent = text;
      track.dataset.direction = direction;
    },

    async send(dot?: "request" | "failure" | "success") {
      if (reducedMotion.matches) {
        return;
      }

      if (dot) {
        packet.dataset.dot = dot;
      } else {
        delete packet.dataset.dot;
      }

      transfer = packet.animate(
        {
          transform: ["translateX(0)", "translateX(100%)"],
          opacity: [0, 1, 1, 0],
          offset: [0, 0.1, 0.9, 1],
        },
        {
          duration: dot ? 500 : 800,
          direction: track.dataset.direction === "left" ? "reverse" : "normal",
          easing: "ease-in-out",
        },
      );
      await transfer.finished;
    },
  };
}

for (const panel of document.querySelectorAll<HTMLElement>(
  ".storage-diagram [data-mode]",
)) {
  const mode = panel.dataset.mode;
  const radio = document.querySelector<HTMLInputElement>(
    'input[name="storage-mode"][value="' + mode + '"]',
  );
  const client = getRoute(panel, "client");
  const storage = getRoute(panel, "storage");
  const destination = panel.querySelector(".destination");
  const status = panel.querySelector('[role="status"]');
  const button = panel.querySelector("button");
  if (!radio || !client || !storage || !destination || !status || !button) {
    continue;
  }

  const style = panel.style;
  const initial = {
    action: button.textContent,
    result: status.textContent,
    destination: destination.textContent,
  };

  const showStep = (label: string, description: string) => {
    button.textContent = label;
    status.textContent = description;
  };

  const pin = async () => {
    panel.classList.remove("offline");
    destination.textContent = initial.destination;
    style.setProperty("--preview", "none");
    style.setProperty("--copy", "none");
    client.set("Read", "left");
    storage.set("Pin", "left");
    showStep("Pinning...", "Pinning a copy");
    await storage.send();
    style.removeProperty("--copy");

    showStep("Reading...", "Reading the pinned copy");
    await client.send();
    style.removeProperty("--preview");
    showStep(initial.action, initial.result);
    next = readOffline;
  };

  const readOffline = async () => {
    panel.classList.add("offline");
    destination.textContent = "0 requests";
    style.setProperty("--preview", "none");
    storage.set("Offline", "left");
    client.set("GET", "right");
    showStep("Reading...", "Reading offline");
    await client.send("request");
    client.set("Read", "left");
    await client.send();
    style.removeProperty("--preview");
    showStep("Reconnect", "Read from pinned copy");
  };

  const save = async () => {
    style.removeProperty("--preview");
    style.setProperty("--saved", "none");
    style.setProperty("--copy", "none");
    client.set("PUT", "right");
    storage.set("Write", "right");
    showStep("Saving...", "Saving locally");
    await client.send();
    style.removeProperty("--copy");
    await storage.send();
    style.removeProperty("--saved");
    showStep(initial.action, initial.result);
    next = readBack;
  };

  const readBack = async () => {
    style.setProperty("--preview", "none");
    client.set("GET", "right");
    storage.set("Read", "left");
    showStep("Reading...", "Reading from disk");
    await client.send("request");
    await storage.send();
    client.set("Photo", "left");
    await client.send();
    style.removeProperty("--preview");
    showStep("Save photo", "Read from local disk");
  };

  const testRetry = async () => {
    style.setProperty("--rejected", "none");
    style.setProperty("--accepted", "none");
    style.setProperty("--logged-failure", "none");
    style.setProperty("--logged-success", "none");
    style.setProperty("--copy", "none");
    destination.textContent = "No attempts";
    client.set("PUT", "right");
    showStep("Sending...", "First PUT");
    await client.send();

    showStep("503 error", "503 SlowDown");
    await storage.send("failure");
    destination.textContent = "503 SlowDown";
    style.removeProperty("--logged-failure");
    client.set("503", "left");
    await client.send("failure");
    style.removeProperty("--rejected");

    client.set("Retry", "right");
    showStep("Retrying...", "Retrying PUT");
    await client.send();
    style.removeProperty("--copy");

    showStep("200 OK", "Retry succeeded");
    await storage.send("success");
    destination.textContent = initial.destination;
    style.removeProperty("--logged-success");
    client.set("200", "left");
    await client.send("success");
    style.removeProperty("--accepted");
    showStep(initial.action, initial.result);
  };

  const start = mode === "cache" ? pin : mode === "pocket" ? save : testRetry;
  let next = start;

  const play = async (action: () => Promise<void>) => {
    transfer?.cancel();
    button.setAttribute("aria-disabled", "true");
    next = start;

    try {
      await action();
    } catch (error) {
      if (error instanceof DOMException && error.name === "AbortError") {
        return;
      }
      throw error;
    }
    button.removeAttribute("aria-disabled");
  };

  button.hidden = false;
  button.addEventListener("click", () => {
    if (!button.hasAttribute("aria-disabled")) {
      void play(next);
    }
  });
  radio.addEventListener("change", () => void play(start));
  if (radio.checked) {
    void play(start);
  }
}
