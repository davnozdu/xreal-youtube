# XREAL YouTube

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

YouTube для очков XREAL One Pro без браузера и без Android: маленький сервис в Docker
на NAS, очки рисуют свой интерфейс на кнопках (как клиент Plex, [xreal-plex](https://github.com/davnozdu/xreal-plex)).

- Вход в аккаунт по коду на **youtube.com/activate**: очки показывают код, его вводят на телефоне.
- Вкладки: Home (рекомендации), Subscriptions, Liked, Music, History, Playlists, Channels; поиск.
- Видео: H.264 до 1080p + AAC (аппаратный декодер очков), HLS через этот сервис — очкам не нужен
  прямой доступ к googlevideo (YouTube привязывает ссылки к адресу запросившего).
- Звук всегда в языке оригинала: автодубли YouTube (английский, русский и остальные) не берутся,
  даже когда YouTube помечает дубль как default для интерфейсного языка.
- Если у ролика нет рабочего H.264 (YouTube иногда оставляет только VP9), сервис перекодирует
  лучший VP9 до 1080p в H.264 на видеоядре NAS (VAAPI, `/dev/dri`); 4K не берётся никогда.
- Пароль: переменная `PASSWORD`, тогда все адреса начинаются с `/p/<пароль>`.
- Превью уменьшаются на сервере под карточки (`/thumb?u=…&w=&h=`), кэш в `/data/thumbs`.

## API (XML, как у Plex)

| Путь | Что |
|---|---|
| `/status` | вошли ли, имя аккаунта |
| `/signin/start`, `/signin/poll`, `/signout` | вход по коду |
| `/tabs` | вкладки |
| `/home`, `/subscriptions`, `/music`, `/history`, `/playlists`, `/channels` | ленты; `?next=` — следующая страница |
| `/playlist?id=`, `/channel?id=`, `/search?q=` | плейлист, канал, поиск |
| `/play/<id>` | `<Play video="/hls/….m3u8">` для плеера |
| `/thumb?u=&w=&h=` | JPEG превью |

## Установка

`docker-compose.yml` в Container Station (порт 27200, данные `/data`). Образ
`ghcr.io/davnozdu/xreal-youtube:latest` собирает GitHub Actions.

## Откуда код YouTube

`src/api` и вспомогательные модули — из [Stream Tube Desktop](https://github.com/Avaneesh-Inamdar/Stream-Tube-Desktop)
(MIT, © его автор, см. `LICENSE.streamtube`, коммит в `src/api/UPSTREAM`); UI-части заменены
заглушками (`src/player.rs`, `src/links.rs`, `src/feed.rs`, `src/downloads.rs`). Сервер для очков —
`src/main.rs`.

## Поддержать проект

Проект делается в свободное время и бесплатно. Если он сэкономил вам время — можно отблагодарить:

[![GitHub Sponsors](https://img.shields.io/badge/GitHub%20Sponsors-%D0%BE%D1%82%20%245-EA4AAA?labelColor=24292f&logo=githubsponsors&logoColor=white)](https://github.com/sponsors/davnozdu) [![PayPal](https://img.shields.io/badge/PayPal-%D0%BF%D0%BE%D0%B4%D0%B4%D0%B5%D1%80%D0%B6%D0%B0%D1%82%D1%8C%20%D0%BF%D1%80%D0%BE%D0%B5%D0%BA%D1%82-00457C?labelColor=0070ba&logo=paypal&logoColor=white)](https://paypal.me/davnozdu) [![ЮMoney](https://davnozdu.github.io/support/badges/yoomoney.svg)](https://yoomoney.ru/to/41001241988579)

Спонсорство по желанию: код и релизы остаются открытыми для всех.
