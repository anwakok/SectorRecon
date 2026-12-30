import { KeyboardEvent, useEffect, useLayoutEffect, useRef, useState } from "react";

export interface MenuItem {
  label: string;
  onSelect: () => void;
  danger?: boolean;
  /** Draws a line above the item. */
  separated?: boolean;
}

interface Props {
  x: number;
  y: number;
  title: string;
  items: MenuItem[];
  onClose: () => void;
}

export function ContextMenu({ x, y, title, items, onClose }: Props) {
  const menu = useRef<HTMLDivElement>(null);
  const [position, setPosition] = useState({ left: x, top: y });

  useLayoutEffect(() => {
    const element = menu.current;
    if (!element) return;
    const before = document.activeElement;
    setPosition({
      left: Math.max(4, Math.min(x, window.innerWidth - element.offsetWidth - 4)),
      top: Math.max(4, Math.min(y, window.innerHeight - element.offsetHeight - 4)),
    });
    element.querySelector("button")?.focus();
    return () => {
      if (before instanceof HTMLElement) before.focus({ preventScroll: true });
    };
  }, [x, y]);

  useEffect(() => {
    const outside = (e: Event) => {
      if (!(e.target instanceof Node && menu.current?.contains(e.target))) onClose();
    };
    window.addEventListener("pointerdown", outside, true);
    window.addEventListener("wheel", outside, true);
    window.addEventListener("blur", onClose);
    return () => {
      window.removeEventListener("pointerdown", outside, true);
      window.removeEventListener("wheel", outside, true);
      window.removeEventListener("blur", onClose);
    };
  }, [onClose]);

  const onKeyDown = (e: KeyboardEvent) => {
    e.stopPropagation();
    if (e.key === "Escape" || e.key === "Tab") {
      e.preventDefault();
      onClose();
      return;
    }
    const step = e.key === "ArrowDown" ? 1 : e.key === "ArrowUp" ? -1 : 0;
    if (step === 0) return;
    e.preventDefault();
    const buttons = [...(menu.current?.querySelectorAll("button") ?? [])];
    const at = buttons.indexOf(document.activeElement as HTMLButtonElement);
    buttons[(at + step + buttons.length) % buttons.length]?.focus();
  };

  return (
    <div
      ref={menu}
      role="menu"
      aria-label={title}
      onKeyDown={onKeyDown}
      onContextMenu={(e) => e.preventDefault()}
      className="fixed z-30 min-w-52 rounded-md border border-slate-700 bg-slate-900 py-1 text-[13px] shadow-xl"
      style={position}
    >
      <div className="max-w-72 truncate px-3 pb-1 text-xs text-slate-500">{title}</div>
      {items.map((item) => (
        <button
          key={item.label}
          role="menuitem"
          onClick={() => {
            onClose();
            item.onSelect();
          }}
          className={`block w-full px-3 py-1 text-left outline-none focus:bg-slate-800 hover:bg-slate-800 ${
            item.danger ? "text-rose-300" : "text-slate-100"
          } ${item.separated ? "mt-1 border-t border-slate-800 pt-1.5" : ""}`}
        >
          {item.label}
        </button>
      ))}
    </div>
  );
}
