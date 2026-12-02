import type { Scenario } from "./types";

export const scenarios: Scenario[] = [
  {
    id: "first-run",
    label: "First run",
    detail: "Fresh install, no cloud folder",
  },
  { id: "setup", label: "Setup", detail: "Choose a cloud folder" },
  { id: "empty", label: "Empty", detail: "Provider set, no roots" },
  { id: "populated", label: "Populated", detail: "File viewer" },
  { id: "conflicts", label: "Conflicts", detail: "Resolver" },
  { id: "all-projects", label: "All projects", detail: "Project grid" },
  { id: "git-missing", label: "Git missing", detail: "Install-git banner" },
  { id: "unlinked-project", label: "Unlinked project", detail: "Cloud project not yet bound" },
  { id: "include-list-editor", label: "Include-list editor", detail: "Settings Patterns tab" },
  { id: "oversized-entry", label: "Oversized entry", detail: "TooLarge file weight" },
  { id: "sensitive-files", label: "Sensitive files", detail: "Secret and token hints in the tree" },
  {
    id: "encryption-undecided",
    label: "Encryption undecided",
    detail: "Existing user with sensitive files, undecided",
  },
  {
    id: "encryption-on-elsewhere",
    label: "Encryption on elsewhere",
    detail: "Encryption turned on by another Mac",
  },
  { id: "encryption-locked", label: "Encryption locked", detail: "One Secret change held" },
];

export const defaultScenarioId = "populated";

export function getScenario(id: string): Scenario | undefined {
  return scenarios.find((scenario) => scenario.id === id);
}
