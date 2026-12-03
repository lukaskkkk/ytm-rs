# Este fork

Fork de [grapedjuice/ytm-rs](https://github.com/grapedjuice/ytm-rs) com o **Media Cover PiP**
no lugar do mini player (só no Windows; no Linux e no macOS o mini player original continua).

- **Ctrl+M** ou o botão de mini player da barra abre o PiP ao lado da janela do app; de novo,
  fecha. Dentro do PiP, Ctrl+M, Esc, o **X** e "Esconder" também fecham.
- Duplo clique no PiP traz a janela do app para a frente.
- "Editar metadados" (menu ☰) já chega no app (`Cmd::EditMetadata`), mas ainda não faz nada.
- Posição, tamanhos, modo e configurações do PiP ficam em `<pasta de dados do ytm-rs>\pip\window.json`.

## Onde está o código

Tudo do fork fica separado, para que as atualizações do original quase nunca conflitem:

| Arquivo | O que é |
| --- | --- |
| `src/ui/pip/mod.rs` | Ponte entre o app e o PiP: estado do player → PiP, comandos do PiP → app |
| `src/ui/pip/window.rs` | A janela Win32 + WebView (vinda do Media Cover PiP) |
| `src/ui/pip/index.html` | A interface do PiP (a mesma do Media Cover PiP, com 2 ajustes) |
| `src/ui/mod.rs` | **Único arquivo do original alterado**: 3 trechos marcados com `pip` |

Os 3 trechos em `src/ui/mod.rs`:

1. `mod pip;` (junto dos outros `mod`);
2. `pip::tick(self, ctx);` logo antes de `for a in std::mem::take(&mut self.actions)`;
3. `&& !pip::take_over(self, ctx, on)` no `if let Some(on) = self.mini.take_request()`.

## Como trazer as atualizações do original

Os remotes já estão configurados:

- `origin` → o seu fork (`lukaskkkk/ytm-rs`)
- `upstream` → o original (`grapedjuice/ytm-rs`)

### Jeito rápido (script)

```powershell
powershell -ExecutionPolicy Bypass -File .\scripts\sync-upstream.ps1
```

Ele busca o original, junta na sua branch atual, compila e roda o clippy. Se tudo passar,
basta `git push`.

### Passo a passo (o que o script faz)

```powershell
git fetch upstream
git merge upstream/main
cargo build --locked
git push
```

Use **merge**, não rebase: o histórico do fork continua igual ao que já está no GitHub e
não precisa de `push --force`.

### Se der conflito

Quase sempre vai ser em `src/ui/mod.rs`, quando eles mexerem perto de um dos 3 trechos.
Resolva mantendo a versão deles e recolocando a linha do fork (veja a lista acima), depois:

```powershell
git add src/ui/mod.rs
git commit
```

Outras coisas que podem quebrar a compilação (sem conflito no git):

- eles renomearem algo que o `src/ui/pip/mod.rs` usa (`app.toggle()`, `app.next()`,
  `app.queue.repeat`, `heard_like_action`, `show_window`...): o `cargo build` aponta a linha;
  ajuste só o `pip/mod.rs`;
- eles mudarem a versão do crate `windows` ou do `wry`: ajuste o `pip/window.rs`.

### Com que frequência

Eles lançam versões muito seguido, mas não é preciso acompanhar cada uma. Sincronize
quando quiser uma novidade deles, ou uma vez por semana. Quanto mais tempo entre as
sincronizações, maior a chance de conflito, mas ele continua pequeno porque o fork mexe em
só 3 lugares do código deles.

O botão **Sync fork** do GitHub, na página do seu fork, faz o mesmo merge direto no GitHub.
Ele só funciona quando não há conflito; depois disso, rode `git pull` aqui.
