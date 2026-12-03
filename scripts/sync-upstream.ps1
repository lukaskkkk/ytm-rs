# Fork: traz as atualizações do ytm-rs original (upstream) para a branch atual,
# compila e roda o clippy. Não envia nada para o GitHub: depois de conferir, rode `git push`.
# Veja FORK.md.

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path -Parent $PSScriptRoot)

if (git status --porcelain) {
    Write-Host 'Há alterações não salvas (commit ou stash antes de sincronizar).' -ForegroundColor Red
    exit 1
}

if (-not (git remote | Select-String -Quiet '^upstream$')) {
    git remote add upstream https://github.com/grapedjuice/ytm-rs.git
}

git fetch upstream
if ($LASTEXITCODE -ne 0) { exit 1 }

$branch = git branch --show-current
$behind = git rev-list --count "HEAD..upstream/main"
if ($behind -eq '0') {
    Write-Host "Já está em dia com o original."
    exit 0
}
Write-Host "Trazendo $behind commit(s) do original para '$branch'..."

git merge --no-edit upstream/main
if ($LASTEXITCODE -ne 0) {
    Write-Host ''
    Write-Host 'Conflito. Arquivos para resolver:' -ForegroundColor Yellow
    git diff --name-only --diff-filter=U
    Write-Host 'Resolva (veja "Se der conflito" no FORK.md), depois: git add <arquivo>; git commit'
    exit 1
}

cargo build --locked
if ($LASTEXITCODE -ne 0) {
    Write-Host 'O merge entrou, mas não compila: ajuste src/ui/pip/ (veja FORK.md).' -ForegroundColor Yellow
    exit 1
}
cargo clippy --locked --all-targets -- -D warnings
if ($LASTEXITCODE -ne 0) { exit 1 }

Write-Host ''
Write-Host "Pronto. Confira o app e envie com: git push" -ForegroundColor Green
