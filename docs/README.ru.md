# Vitals

[English](../README.md) · [Установка](#установка) · [MCP](#mcp) · [Перенос данных](SQLITE.md)

Сон у меня был в Garmin, тренировки в Hevy, а анализы лежали в папке с PDF. Чтобы понять, как я спал после последних пяти тренировок, приходилось вручную сверять даты.

В Vitals всё это видно на одной временной шкале. Можно наложить дни тренировок на график пульса в покое, отметить начало приёма добавки и посмотреть, как менялись показатели в анализах.

![Обзор Vitals](../gifs/dashboard_ru.gif)

https://github.com/user-attachments/assets/d1407180-9ee2-4c6d-b604-b8bc534db151

## Что можно отслеживать

| Раздел | Данные |
| --- | --- |
| Зал и восстановление | Подходы и повторения из Hevy, фазы сна, ВСР, стресс и Body Battery из Garmin, питание и цели по КБЖУ |
| Вес и состав тела | Среднее за неделю, фото прогресса, сканы InBody и МедАсс. Если за день есть несколько записей, ручной ввод и сканы получают приоритет над весом из Garmin. |
| Анализы и уход | Лабораторные показатели, заключения врачей со сканами, импорт VCF, добавки, фотодневник кожи, места инъекций ГПП-1 и журнал ГЗТ |
| События дня | Заметки из Telegram, CO₂, температура и влажность в спальне с [датчика на ESP32](../firmware/environment-station/README.md) |

Ненужные модули можно отключить в настройках. Для врача можно собрать отдельный отчёт и открыть его по ссылке с паролем или скачать в виде HTML-файла.

## Установка

Приложение рассчитано на одного человека. В одном контейнере работают сервер на Rust, интерфейс на React и планировщик. Данные хранятся на локальном диске в SQLite. Интерфейс доступен на русском и английском.

> **Уже используешь PostgreSQL?** Перед сменой контейнеров прочитай [инструкцию по переносу](SQLITE.md). Версия на Python, PostgreSQL и Redis сохранилась в [отдельной ветке](https://github.com/ilodezis/vitals/tree/legacy/python-postgres-redis).

Для Linux на AMD64 или ARM64 понадобятся Docker с Compose, curl, OpenSSL и `htpasswd` (пакет `apache2-utils` в Debian и Ubuntu).

```sh
umask 077
mkdir vitals && cd vitals
release=https://github.com/ilodezis/vitals/releases/download/v1.0.0
curl -fLsS "$release/compose.yaml" -o compose.yaml
curl -fLsS "$release/env.example" -o .env
mkdir -p data/db backups/sqlite web/static/uploads
```

Сгенерируй два разных секрета и хеш пароля. Последняя команда попросит ввести пароль.

```sh
openssl rand -hex 48
openssl rand -hex 48
htpasswd -nBC 12 owner | cut -d: -f2
```

В `.env` запиши первый секрет в `VITALS_SESSION_SECRET`, второй в `VITALS_MCP_CLIENT_SECRET`. В `VITALS_AUTH_PASSWORD_HASH` вставь весь хеш в одинарных кавычках. Оставь `VITALS_AUTH_USERNAME=owner` и укажи свой часовой пояс IANA в `VITALS_TIMEZONE`. Только для локального HTTP выставь `VITALS_COOKIE_SECURE=false`. Для HTTPS оставь `true`.

Контейнер работает с правами пользователя и группы 1000. Если ты уже владеешь файлами как 1000:1000, пропусти первую команду.

```sh
sudo chown 1000:1000 .env data/db backups/sqlite web/static/uploads
docker compose up -d --wait
curl -fsS http://127.0.0.1:8000/health
```

Открой [Vitals](http://127.0.0.1:8000) на компьютере с Docker. Для удалённого доступа подойдёт SSH-туннель или обратный прокси с HTTPS. Чтобы включить вход по ключу доступа, укажи в `VITALS_PUBLIC_ORIGIN` точный HTTPS-адрес без пути.

<details>
<summary>Проверка подписи образа через Cosign</summary>

```sh
cosign verify ghcr.io/ilodezis/vitals:1.0.0 \
  --certificate-identity 'https://github.com/ilodezis/vitals/.github/workflows/ci.yml@refs/heads/master' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```

В [релизе](https://github.com/ilodezis/vitals/releases/latest) есть контрольная сумма образа и перечни компонентов SPDX для обеих архитектур.
</details>

## MCP

В клиенте укажи `https://<твой-домен>/mcp/` и данные OAuth из [.env](../.env.example). Для локального клиента без OAuth задай в `VITALS_MCP_AGENT_TOKEN` отдельный случайный токен длиной от 32 символов и передавай его как Bearer-токен.

Попробуй спросить «Сравни мой сон в дни тренировок и отдыха за прошлый месяц». Среди [49 инструментов](../rust/vitals-mcp/src/assets/tools.json) есть запись и удаление данных, а также изменение настроек. Подключай только доверенные клиенты.

![Запрос данных через MCP](../gifs/MCP_ru.gif)

## Данные и резервные копии

История хранится в `data/db/vitals.db`, временные данные — в `runtime.db`. На второй файл указывает настройка со старым названием `VITALS_REDIS_URL`. Встроенный клиент Garmin сохраняет сессию в томе Docker. За даты и часовые пояса отвечает Jiff.

Если включить распознавание документов или отчёты с ИИ, Vitals отправит нужные для запроса данные провайдеру модели через OpenRouter. Клиент MCP тоже может передавать записи своему провайдеру.

Ежедневные копии в `backups/sqlite/` включают основную базу, загрузки и сессию Garmin. Сохрани `.env` отдельно. Перед обновлением [проверь резервную копию](SQLITE.md#daily-snapshots-and-recovery), замени `compose.yaml` файлом из нового релиза и выполни `docker compose up -d --wait` в прежней папке. Сохрани существующий `.env` и каталоги данных.

[Разработка](../CONTRIBUTING.md) · [Безопасность](../SECURITY.md) · [Поддержать проект](../README.md#support) · [Лицензия](../LICENSE)
