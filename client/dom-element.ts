/** Accept elements from their own window, including an embedded board's document. */
export function isHTMLElement(value: unknown): value is HTMLElement {
  if (!value || typeof value !== "object" || !("ownerDocument" in value)) return false;
  const document = value.ownerDocument;
  if (!document || typeof document !== "object" || !("defaultView" in document)) return false;
  const view = document.defaultView;
  if (
    !view ||
    typeof view !== "object" ||
    !("HTMLElement" in view) ||
    typeof view.HTMLElement !== "function"
  )
    return false;
  const prototype: unknown = view.HTMLElement.prototype;
  return Boolean(
    prototype &&
    typeof prototype === "object" &&
    Object.prototype.isPrototypeOf.call(prototype, value),
  );
}
