import React from "react";
import ReactDOM from "react-dom/client";
import { CompactApp, getCompactSurface } from "./CompactApp";
import "./styles/globals.css";
import "./styles/surfaces/notch-tray.css";

const root = document.getElementById("root");
if (!root) throw new Error("Missing #root element");
const surface = getCompactSurface();
if (!surface) throw new Error("surface.html requires ?surface=notch or ?surface=tray");

ReactDOM.createRoot(root).render(
  <React.StrictMode>
    <CompactApp surface={surface} />
  </React.StrictMode>,
);
