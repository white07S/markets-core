import { useEffect, useState } from "react";

/**
 * The current value of a theme variable, for the few places CSS cannot reach (a chart drawn on a
 * canvas). It follows the colour scheme, whether chosen with the switch or by the device.
 */
export function useCssVar(name: `--${string}`): string {
  const read = () => getComputedStyle(document.documentElement).getPropertyValue(name).trim();
  const [value, setValue] = useState(read);

  useEffect(() => {
    const update = () => setValue(getComputedStyle(document.documentElement).getPropertyValue(name).trim());
    update();
    const attributes = new MutationObserver(update);
    attributes.observe(document.documentElement, { attributes: true, attributeFilter: ["data-scheme"] });
    const device = window.matchMedia("(prefers-color-scheme: dark)");
    device.addEventListener("change", update);
    return () => {
      attributes.disconnect();
      device.removeEventListener("change", update);
    };
  }, [name]);

  return value;
}
