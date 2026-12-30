# local-web

The fleet server, the mobile gateway and the update agent serve their HTTP APIs
on a loopback address and have no login. Listening on loopback keeps other
machines out, but not a web page that the user has open: its site can point its
own name at `127.0.0.1` (DNS rebinding), or send a form to a local port.

`local_web::require_local` is an axum middleware that answers `403` to a request
whose `Host` is not `localhost` or a loopback address, and to a request that can
change something (not `GET` or `HEAD`) whose `Origin` is another site. Programs
such as curl send no `Origin` and are not affected.

A reverse proxy in front of these servers must send `Host: localhost`, and must
do its own login.
