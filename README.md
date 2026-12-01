# RusTunnel v2 (TLS 1.3 + Yamux + Fallback + SOCKS5/HTTP)

## Что нового в v2
- **Сервер:**
  - Автоперезагрузка `server.toml` и TLS-сертификатов (по изменению файлов и по `SIGHUP`).
  - Мультиплексирование `Yamux` (с обратной совместимостью с прямым режимом).
  - Буферы проброса 64 КБ, таймауты на TLS/idle, лимит соединений `max_connections`.
  - Учёт трафика и сессий по пользователям на `127.0.0.1:9100/metrics` (формат Prometheus).
- **Клиент (`client-gui`):**
  - Без окна консоли на Windows (в `--release`).
  - Множественные профили с автосохранением в `client.toml` + импорт/экспорт `rustunnel://`.
  - Темы День/Ночь, справка по `F1`, сворачивание в трей (Windows/macOS).
  - Локальный HTTP-прокси (`127.0.0.1:8080`) + системный прокси Windows в один клик.
  - Автоподключение, автозапуск Windows, кнопка «Пинг / Тест», текущая скорость TX/RX.

## Сборка клиента (Windows / macOS / Linux)
```bash
cargo build --release -p client-gui
```

## Кросс-сборка сервера с macOS под Linux
```bash
cargo zigbuild --release -p server --target x86_64-unknown-linux-musl
scp target/x86_64-unknown-linux-musl/release/server root@example.com:/root/server.new
```
На сервере:
```bash
systemctl stop rus-tunnel && mv /root/server.new /root/server && chmod +x /root/server && systemctl start rus-tunnel
```

## Включение TCP BBR на VPS (рекомендуется)
```bash
cat << 'EOF' >> /etc/sysctl.conf
net.core.default_qdisc = fq
net.ipv4.tcp_congestion_control = bbr
EOF
sysctl -p
```
