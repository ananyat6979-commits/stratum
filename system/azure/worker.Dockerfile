# The two kinds of model server. Build it from the folder above:
#
#   docker build --file azure/worker.Dockerfile --target model .
#   docker build --file azure/worker.Dockerfile --target stand-in .

FROM ollama/ollama:0.40.25 AS full
ARG MODEL=qwen2.5:0.5b
ENV OLLAMA_MODELS=/models
RUN ollama serve & until ollama list > /dev/null 2>&1; do sleep 1; done; ollama pull "$MODEL" \
 && rm -rf /usr/lib/ollama/*cuda* /usr/lib/ollama/vulkan /usr/lib/ollama/include

# The same server without its 4 GB of GPU libraries, and with the model inside, so that
# a new copy starts without a download. Container Apps refuses images above 8 GB.
FROM ubuntu:24.04 AS model
RUN useradd --create-home ollama
COPY --from=full /usr/bin/ollama /usr/bin/
COPY --from=full /usr/lib/ollama /usr/lib/ollama
COPY --from=full --chown=ollama /models /models
ARG MODEL=qwen2.5:0.5b
ENV OLLAMA_HOST=0.0.0.0:11434 OLLAMA_MODELS=/models MODEL=${MODEL}
USER ollama
EXPOSE 11434
# Loads the model at once, so that the first question does not wait for it.
CMD ["sh", "-c", "(until ollama run \"$MODEL\" \"\" > /dev/null 2>&1; do sleep 1; done) & exec ollama serve"]

# Takes half a second per answer and runs no model. See ../stand_in_worker.py.
FROM python:3.13-alpine AS stand-in
COPY stand_in_worker.py /
EXPOSE 11434
USER nobody
# Python alone would ignore the request to stop.
CMD ["sh", "-c", "trap exit TERM; python /stand_in_worker.py --seconds 0.5 --slots 4 & wait"]
