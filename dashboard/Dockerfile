FROM python:3.14-alpine@sha256:9d944bbbe74e157fd2489f44c5217fdf29c5edde90a11f1a99626570ae0ce193
WORKDIR /app
COPY --chmod=444 server.py index.html /app/
USER 64731:64731
ENTRYPOINT ["python3", "-I", "/app/server.py"]
CMD ["serve", "--data", "/data", "--tokens", "/run/secrets/tokens", "--socket", "/socket/http.sock"]
