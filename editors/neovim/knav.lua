-- Drop-in Neovim (0.11+ / 0.12) configuration for knav.
-- Source this file or drop it in ~/.config/nvim/lua/plugins/knav.lua

vim.lsp.config("knav", {
  cmd = { "knav", "serve" },
  filetypes = { "kotlin", "java" },
  root_markers = {
    "settings.gradle.kts",
    "settings.gradle",
    ".knav",
    ".git",
  },
})

vim.lsp.enable("knav")

-- Recommended code-review keymaps (attached when knav starts)
vim.api.nvim_create_autocmd("LspAttach", {
  group = vim.api.nvim_create_augroup("KnavKeymaps", { clear = true }),
  callback = function(ev)
    local client = vim.lsp.get_client_by_id(ev.data.client_id)
    if not client or client.name ~= "knav" then
      return
    end
    local opts = { buffer = ev.buf, silent = true }
    vim.keymap.set("n", "gd", vim.lsp.buf.definition, opts)
    vim.keymap.set("n", "gt", vim.lsp.buf.type_definition, opts)
    vim.keymap.set("n", "gi", vim.lsp.buf.implementation, opts)
    vim.keymap.set("n", "gr", vim.lsp.buf.references, opts)
    vim.keymap.set("n", "K", vim.lsp.buf.hover, opts)
    vim.keymap.set("n", "<leader>rn", vim.lsp.buf.rename, opts)
    vim.keymap.set("n", "<leader>ci", vim.lsp.buf.incoming_calls, opts)
    vim.keymap.set("n", "<leader>co", vim.lsp.buf.outgoing_calls, opts)
    vim.keymap.set("n", "<leader>ws", vim.lsp.buf.workspace_symbol, opts)
    vim.keymap.set("n", "<leader>ds", vim.lsp.buf.document_symbol, opts)
  end,
})
