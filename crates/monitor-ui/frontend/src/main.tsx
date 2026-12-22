import React, { useState } from "react";
import ReactDOM from "react-dom/client";
import App from "./App";
import { ConnectScreen, needsGatewayConnection } from "./ConnectScreen";
import "./styles/globals.css";
import "./styles/surfaces/shell.css";
import "./styles/surfaces/overview.css";
import "./styles/surfaces/accounts.css";
import "./styles/surfaces/logs.css";
import "./styles/surfaces/settings.css";
import "./styles/surfaces/notch-tray.css";

const Root = () => {
  const [connected, setConnected] = useState(() => !needsGatewayConnection());
  return connected ? <App /> : <ConnectScreen onConnected={() => setConnected(true)} />;
};

const root = document.getElementById("root");
if (!root) throw new Error("Missing #root element");

ReactDOM.createRoot(root).render(
  <React.StrictMode>
    <Root />
  </React.StrictMode>,
);
