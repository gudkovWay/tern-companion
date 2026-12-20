# Tern Companion — локальный запуск (Linux)

Из корня worktree, под своим пользователем:

```sh
"$HOME/.config/worktrunk/projects/guarded-run" --need 3G --wait 60 --exclusive-key "$PWD" -- env CARGO_BUILD_JOBS=2 cargo build --release --offline --locked
scripts/start-local.sh --pair
```

Скрипт работает на переднем плане под `guarded-run`. Он запускает GigaAM с `--preload` на `127.0.0.1:7391`, затем release-бинарник на `127.0.0.1:7390`. `Ready` означает успешный `curl -sf` к `/v1/health` с `stt.ok` и `stt.loaded`. Нужны Python 3 с pidfd, curl, локальный venv и кеши из [API.md](API.md). Для проектов нужны `git`, `wt` и `~/.config/agents/work-repos.yaml`; для GitLab — настроенный `glab` на ПК.

- `--pair` печатает `Pair code: XXX-XXX` и `Pair link: tern://cockpit-pair?code=XXXXXX`. Введи код на телефоне или открой ссылку для выбранного доверенного ПК. Не пересылай код и не публикуй вывод запуска. Действует 10 минут, до первой привязки или пятой ошибки. Код позволяет заменить прежний ключ устройства после переустановки APK.
- `POST /v1/auth/pair-claim` выдаёт Bearer через приватный туннель. Копировать `token` и `pairing-token` не нужно. Старый `register-device` остаётся доступен с двумя секретами. Все файлы секретов в `~/.config/tern-companion/` имеют права `0600`.
- Обычно запускай `scripts/start-local.sh`. Для отзыва старого Bearer останови сервис и запусти `scripts/start-local.sh --rotate-token --pair`. Токен сменится для **всех** клиентов; без `--pair` новый код не создаётся. Ключи устройств не удаляются.
- В Android направляй `page_proxy(RemoteLocalhost::Host)` только на `127.0.0.1:7390`. `7391` — внутренний STT без Bearer. Не публикуй порты в LAN. Форматы запросов и правила подписания — в [API.md](API.md).
- Остановка: `Ctrl+C` или **из второго терминала** `scripts/start-local.sh --stop` от того же пользователя с тем же `XDG_RUNTIME_DIR`. PID-файлы находятся в `$XDG_RUNTIME_DIR/tern-companion/` (без XDG — `~/.config/tern-companion/tern-companion/`). Проверяются время старта и команда; посторонние процессы не останавливаются. При выходе любой службы вторая тоже завершается.

Проверка количества проектов без печати заголовка авторизации, путей и веток (Bash, без `set -x`):

```sh
printf 'Authorization: Bearer %s\n' "$(< ~/.config/tern-companion/token)" |
  curl -q --noproxy '*' -sf -H @- http://127.0.0.1:7390/v1/projects |
  jq '{projects: (.projects|length), worktrees: ([.projects[].worktrees[]]|length), errors: ([.projects[]|select(.inventoryError)]|length)}'
```
