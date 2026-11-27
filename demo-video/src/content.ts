// Facts: ../README.md, ../skills/fastuse/SKILL.md and ../src/server.rs.
// read_tree is the native benchmark operation; get_window_state is its MCP tool.
export const INSTALL = 'irm https://github.com/anassagd432/fastuse/releases/latest/download/install.ps1 | iex';
export const REPO = 'github.com/anassagd432/fastuse';
export const DESKTOP_CALL = {
  jsonrpc: '2.0', id: 1, method: 'tools/call',
  params: {name: 'act', arguments: {window: 'Notepad', steps: [
    {tool: 'type_text', text: 'Ship without interruption.\n'},
    {tool: 'click', target: 'Edit'},
  ]}},
};
export const BROWSER_CALL = {
  jsonrpc: '2.0', id: 2, method: 'tools/call',
  params: {name: 'browser_act', arguments: {steps: [
    {tool: 'navigate', url: 'https://github.com/anassagd432/fastuse'},
    {tool: 'click', target: 'Issues'},
    {tool: 'fill', target: 'Search', value: 'is:open'},
    {tool: 'press', key: 'Enter'},
  ]}},
};
export const METRICS = [
  {name: 'list_windows', legacy: 437, fast: 0.9},
  {name: 'read_tree', legacy: 160, fast: 29},
  {name: 'type 20 chars', legacy: 153, fast: 3.6},
];
// Five narrative beats, with internal editorial cuts every 2.5–3.5s.
export const CUTS = [0, 210, 390, 570, 735, 900, 1065, 1230, 1380, 1500];
