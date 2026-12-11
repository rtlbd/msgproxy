import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { pointAtConsole } from "./api";
import { ConsoleApp, makeConsoleQueryClient } from "./ConsoleApp";
import "../index.css";

// Before anything asks: the App's pages shown here read /console/v1/view/{id}, read-only.
pointAtConsole();

const root = document.getElementById("root");
if (!root) throw new Error("no #root element");
createRoot(root).render(
  <StrictMode>
    <ConsoleApp queryClient={makeConsoleQueryClient()} />
  </StrictMode>,
);
