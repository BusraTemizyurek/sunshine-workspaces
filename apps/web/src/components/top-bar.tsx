import { useEffect, useRef } from "react";
import { href, onLinkClick } from "../lib/router.js";
import { shyHeader } from "../lib/shy-header.js";
import { Link } from "./link.js";
import { NamespacePicker } from "./namespace-picker.js";
import { ThemeToggle } from "./theme-toggle.js";

export const TopBar = ({ ns, section }: { ns: string; section: "workspaces" | "namespaces" }) => {
  const ref = useRef<HTMLElement>(null);
  useEffect(() => (ref.current ? shyHeader(ref.current) : undefined), []);
  return (
    <header className="topbar" ref={ref}>
      <div className="topbar-inner">
        <Link to={href("/", ns)} className="brand">
          <span className="brand-name">Workspaces</span>
        </Link>
        <nav className="topnav" aria-label="Sections">
          <a
            href={href("/", ns)}
            onClick={onLinkClick(href("/", ns))}
            aria-current={section === "workspaces" ? "page" : undefined}
          >
            Workspaces
          </a>
          <a
            href="/namespaces"
            onClick={onLinkClick("/namespaces")}
            aria-current={section === "namespaces" ? "page" : undefined}
          >
            Namespaces
          </a>
          <a href="/api/v1/docs">API</a>
        </nav>
        <div className="spacer" />
        <NamespacePicker ns={ns} />
        <ThemeToggle />
      </div>
    </header>
  );
};
