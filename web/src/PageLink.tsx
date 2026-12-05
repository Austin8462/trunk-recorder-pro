// Page destinations are links: the browser owns modified clicks, opening a
// tab/window, copying the address and its context menu. Ordinary clicks use
// the dashboard's existing routing without reloading the recorder interface.
import type { AnchorHTMLAttributes } from "react";
import { setView, viewHref, type View } from "./controller.ts";

type Props = Omit<AnchorHTMLAttributes<HTMLAnchorElement>, "href"> & { view: View; path?: (string | number)[] };

export function PageLink({ view, path = [], onClick, ...props }: Props) {
  return <a {...props} href={viewHref(view, ...path)} onClick={(e) => {
    onClick?.(e);
    if (e.defaultPrevented || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey || props.download !== undefined || (props.target && props.target !== "_self")) return;
    e.preventDefault();
    setView(view, ...path);
  }} />;
}
