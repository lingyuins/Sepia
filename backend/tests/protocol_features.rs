use sepia_gateway::protocol::{
    ContentBlock, Protocol, SseDecoder, StreamEvent, ToolChoice, decode_request, decode_response,
    decode_sse, encode_request, encode_response, encode_sse,
};
use serde_json::{Value, json};

#[test]
fn function_tools_and_media_survive_every_provider_mapping() {
    let weather = json!({"type":"function","function":{"name":"weather","description":"Read weather","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}});
    for inbound in [Protocol::OpenAI, Protocol::Anthropic, Protocol::Gemini] {
        let input = match inbound {
            Protocol::OpenAI => json!({
                "model":"alias","messages":[
                    {"role":"user","content":[
                        {"type":"text","text":"Weather?"},
                        {"type":"image_url","image_url":{"url":"data:image/png;base64,aGVsbG8="}}
                    ]},
                    {"role":"assistant","tool_calls":[{"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{\"city\":\"Paris\"}"}}]},
                    {"role":"tool","tool_call_id":"call_weather","content":"sunny"}
                ],"tools":[weather],"tool_choice":"auto","max_tokens":128
            }),
            Protocol::Anthropic => json!({
                "model":"alias","messages":[
                    {"role":"user","content":[
                        {"type":"text","text":"Weather?"},
                        {"type":"image","source":{"type":"base64","media_type":"image/png","data":"aGVsbG8="}}
                    ]},
                    {"role":"assistant","content":[{"type":"tool_use","id":"call_weather","name":"weather","input":{"city":"Paris"}}]},
                    {"role":"user","content":[{"type":"tool_result","tool_use_id":"call_weather","content":"sunny"}]}
                ],"tools":[{"name":"weather","description":"Read weather","input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}],"tool_choice":{"type":"auto"},"max_tokens":128
            }),
            Protocol::Gemini => json!({
                "contents":[
                    {"role":"user","parts":[{"text":"Weather?"},{"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}}]},
                    {"role":"model","parts":[{"functionCall":{"name":"weather","args":{"city":"Paris"},"id":"call_weather"}}]},
                    {"role":"user","parts":[{"functionResponse":{"name":"weather","response":{"result":"sunny"},"id":"call_weather"}}]}
                ],"tools":[{"functionDeclarations":[{"name":"weather","description":"Read weather","parameters":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}]}],"toolConfig":{"functionCallingConfig":{"mode":"AUTO"}},"generationConfig":{"maxOutputTokens":128}
            }),
            Protocol::OpenAIResponses => panic!("outbound-only protocol has no inbound request"),
        };
        let request = decode_request(inbound, input, Some("alias")).unwrap();
        assert_eq!(request.messages.len(), 3, "{inbound:?}");
        assert_eq!(request.tools.len(), 1, "{inbound:?}");
        assert_eq!(request.tools[0].name, "weather");
        assert_eq!(request.tool_choice, ToolChoice::Auto);
        assert!(matches!(
            request.messages[0].content[1],
            ContentBlock::Image { .. }
        ));
        for outbound in [
            Protocol::OpenAI,
            Protocol::Anthropic,
            Protocol::Gemini,
            Protocol::OpenAIResponses,
        ] {
            let wire = encode_request(outbound, &request, "upstream").unwrap();
            if outbound == Protocol::OpenAIResponses {
                assert_eq!(wire["input"][0]["type"], "message");
                assert_eq!(wire["input"][0]["content"][0]["type"], "input_text");
                assert_eq!(wire["input"][0]["content"][1]["type"], "input_image");
                assert_eq!(
                    wire["input"][0]["content"][1]["image_url"],
                    "data:image/png;base64,aGVsbG8="
                );
                assert_eq!(wire["input"][1]["type"], "function_call");
                assert_eq!(wire["input"][1]["call_id"], "call_weather");
                assert_eq!(wire["input"][1]["arguments"], "{\"city\":\"Paris\"}");
                assert_eq!(wire["input"][2]["type"], "function_call_output");
                assert_eq!(wire["input"][2]["call_id"], "call_weather");
                assert_eq!(wire["input"][2]["output"], "sunny");
                assert_eq!(wire["tools"][0]["type"], "function");
                assert_eq!(wire["tools"][0]["name"], "weather");
                assert_eq!(wire["tools"][0]["parameters"]["required"][0], "city");
                assert_eq!(wire["max_output_tokens"], 128);
                continue;
            }
            let reparsed = decode_request(outbound, wire.clone(), Some("upstream")).unwrap();
            let normalize = |messages: &[sepia_gateway::protocol::Message]| {
                messages
                    .iter()
                    .map(|message| {
                        message
                            .content
                            .iter()
                            .map(|block| match block {
                                ContentBlock::ToolResult {
                                    call_id,
                                    content,
                                    is_error,
                                    ..
                                } => ContentBlock::ToolResult {
                                    call_id: call_id.clone(),
                                    name: None,
                                    content: content.clone(),
                                    is_error: *is_error,
                                },
                                block => block.clone(),
                            })
                            .collect::<Vec<_>>()
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(
                normalize(&reparsed.messages),
                normalize(&request.messages),
                "{inbound:?} -> {outbound:?}: {wire}"
            );
            assert_eq!(reparsed.tools, request.tools);
            assert_eq!(reparsed.tool_choice, request.tool_choice);
        }
    }
}

#[test]
fn function_call_json_and_streaming_preserve_ids_arguments_and_finish_reason() {
    for protocol in [
        Protocol::OpenAI,
        Protocol::Anthropic,
        Protocol::Gemini,
        Protocol::OpenAIResponses,
    ] {
        let response = match protocol {
            Protocol::OpenAI => {
                json!({"id":"chat_1","model":"upstream","choices":[{"index":0,"message":{"role":"assistant","content":null,"tool_calls":[{"id":"call_weather","type":"function","function":{"name":"weather","arguments":"{\"city\":\"Paris\"}"}}]},"finish_reason":"tool_calls"}],"usage":{"prompt_tokens":4,"completion_tokens":2}})
            }
            Protocol::Anthropic => {
                json!({"id":"msg_1","model":"upstream","content":[{"type":"tool_use","id":"call_weather","name":"weather","input":{"city":"Paris"}}],"stop_reason":"tool_use","usage":{"input_tokens":4,"output_tokens":2}})
            }
            Protocol::Gemini => {
                json!({"candidates":[{"content":{"role":"model","parts":[{"functionCall":{"name":"weather","args":{"city":"Paris"},"id":"call_weather"}}]},"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":4,"candidatesTokenCount":2}})
            }
            Protocol::OpenAIResponses => {
                json!({"id":"resp_1","object":"response","status":"completed","model":"upstream","output":[{"type":"function_call","call_id":"call_weather","name":"weather","arguments":"{\"city\":\"Paris\"}"}],"usage":{"input_tokens":4,"output_tokens":2}})
            }
        };
        let decoded = decode_response(protocol, response).unwrap();
        assert_eq!(decoded.content.len(), 1);
        let ContentBlock::ToolCall {
            id,
            name,
            arguments,
        } = &decoded.content[0]
        else {
            panic!("missing tool call")
        };
        assert_eq!(id, "call_weather");
        assert_eq!(name, "weather");
        assert_eq!(arguments, "{\"city\":\"Paris\"}");
        let encoded = encode_response(protocol, &decoded);
        assert!(
            encoded.to_string().contains("call_weather"),
            "{protocol:?}: {encoded}"
        );
        let events = vec![
            StreamEvent::ToolCallStart {
                index: 0,
                id: "call_weather".into(),
                name: "weather".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "{\"city\":".into(),
            },
            StreamEvent::ToolCallDelta {
                index: 0,
                arguments: "\"Paris\"}".into(),
            },
            StreamEvent::ToolCallEnd { index: 0 },
            StreamEvent::Stop(sepia_gateway::protocol::FinishReason::ToolUse),
        ];
        let wire = encode_sse(protocol, &events);
        let decoded = decode_sse(protocol, &wire).unwrap();
        assert!(decoded.iter().any(|event| matches!(event, StreamEvent::ToolCallStart { id, name, .. } if id == "call_weather" && name == "weather")), "{protocol:?}: {wire}");
        assert!(decoded.iter().any(|event| matches!(event, StreamEvent::ToolCallDelta { arguments, .. } if arguments.contains("Paris"))), "{protocol:?}: {wire}");
        assert!(
            decoded.contains(&StreamEvent::Stop(
                sepia_gateway::protocol::FinishReason::ToolUse
            )),
            "{protocol:?}: {wire}"
        );
    }
}

#[test]
fn files_and_audio_are_not_silently_discarded() {
    let input = json!({"model":"alias","messages":[{"role":"user","content":[
        {"type":"input_audio","input_audio":{"data":"aGVsbG8=","format":"wav"}},
        {"type":"file","file":{"file_data":"aGVsbG8=","filename":"notes.txt"}}
    ]}],"max_tokens":64});
    let request = decode_request(Protocol::OpenAI, input, Some("alias")).unwrap();
    assert!(matches!(
        request.messages[0].content[0],
        ContentBlock::Audio { .. }
    ));
    assert!(matches!(
        request.messages[0].content[1],
        ContentBlock::File { .. }
    ));
    let encoded = encode_request(Protocol::Gemini, &request, "upstream").unwrap();
    assert_eq!(
        encoded["contents"][0]["parts"][0]["inlineData"]["mimeType"],
        "audio/wav"
    );
    assert!(encoded.to_string().contains("notes.txt"));
    let _: Value = encoded;
}

#[test]
fn gemini_stream_buffers_interleaved_tools_until_each_call_ends() {
    let mut encoder = sepia_gateway::protocol::SseEncoder::new(Protocol::Gemini);
    for index in [3, 9] {
        assert!(
            encoder
                .encode(&[StreamEvent::ToolCallStart {
                    index,
                    id: format!("call_{index}"),
                    name: "weather".into(),
                }])
                .is_empty()
        );
    }
    for (index, arguments) in [(3, "{\"city\":"), (9, "{}"), (3, "\"Paris\"}")] {
        assert!(
            encoder
                .encode(&[StreamEvent::ToolCallDelta {
                    index,
                    arguments: arguments.into(),
                }])
                .is_empty()
        );
    }
    let first = encoder.encode(&[StreamEvent::ToolCallEnd { index: 3 }]);
    let decoded = decode_sse(Protocol::Gemini, &first).unwrap();
    assert!(decoded.iter().any(|event| matches!(event,
        StreamEvent::ToolCallDelta { arguments, .. } if arguments == "{\"city\":\"Paris\"}")));
    assert!(!first.contains("call_9"));
    let second = encoder.encode(&[StreamEvent::ToolCallEnd { index: 9 }]);
    assert!(second.contains("call_9"));
    assert!(!second.contains("call_3"));
}

#[test]
fn mixed_tool_results_preserve_intervening_user_content_in_order() {
    let request = decode_request(
        Protocol::Anthropic,
        json!({
            "model":"alias","max_tokens":64,"messages":[{"role":"user","content":[
                {"type":"text","text":"Before"},
                {"type":"tool_result","tool_use_id":"a","content":"sunny"},
                {"type":"text","text":"Use Celsius"},
                {"type":"image","source":{"type":"url","url":"https://example.test/image.png"}},
                {"type":"tool_result","tool_use_id":"b","content":"windy"},
                {"type":"text","text":"After"}
            ]}]
        }),
        None,
    )
    .unwrap();
    let wire = encode_request(Protocol::OpenAI, &request, "model").unwrap();
    let messages = wire["messages"].as_array().unwrap();
    assert_eq!(
        messages
            .iter()
            .map(|v| v["role"].as_str().unwrap())
            .collect::<Vec<_>>(),
        vec!["user", "tool", "user", "tool", "user"]
    );
    assert_eq!(messages[0]["content"], "Before");
    assert_eq!(messages[1]["tool_call_id"], "a");
    assert_eq!(messages[2]["content"][0]["text"], "Use Celsius");
    assert_eq!(
        messages[2]["content"][1]["image_url"]["url"],
        "https://example.test/image.png"
    );
    assert_eq!(messages[3]["tool_call_id"], "b");
    assert_eq!(messages[4]["content"], "After");
}

#[test]
fn mixed_response_text_media_and_tools_keep_order_in_openai_json() {
    for parts in [
        json!([{"text":"Before"},{"inlineData":{"mimeType":"image/png","data":"aGVsbG8="}},{"text":"After"}]),
        json!([{"inlineData":{"mimeType":"audio/wav","data":"aGVsbG8="}},{"functionCall":{"id":"c","name":"go","args":{}}}]),
    ] {
        let response = decode_response(
            Protocol::Gemini,
            json!({"candidates":[{"content":{"parts":parts},"finishReason":"STOP"}]}),
        )
        .unwrap();
        let encoded = encode_response(Protocol::OpenAI, &response);
        let reparsed = decode_response(Protocol::OpenAI, encoded).unwrap();
        assert_eq!(reparsed.content, response.content);
    }
}

#[test]
fn gemini_remote_audio_keeps_uri_and_mime_in_requests_and_replies() {
    for part in [
        json!({"fileData":{"mimeType":"audio/mpeg","fileUri":"gs://bucket/clip.mp3"}}),
        json!({"file_data":{"mime_type":"audio/mpeg","file_uri":"https://example.test/clip.mp3"}}),
    ] {
        let uri = part
            .pointer("/fileData/fileUri")
            .or_else(|| part.pointer("/file_data/file_uri"))
            .unwrap();
        let request = decode_request(
            Protocol::Gemini,
            json!({"contents":[{"role":"user","parts":[part]}]}),
            Some("alias"),
        )
        .unwrap();
        let native = encode_request(Protocol::Gemini, &request, "upstream").unwrap();
        assert_eq!(
            native["contents"][0]["parts"][0]["fileData"]["fileUri"],
            *uri
        );
        assert_eq!(
            native["contents"][0]["parts"][0]["fileData"]["mimeType"],
            "audio/mpeg"
        );
        let response = decode_response(
            Protocol::Gemini,
            json!({"candidates":[{"content":{"parts":[part]},"finishReason":"STOP"}]}),
        )
        .unwrap();
        let encoded = encode_response(Protocol::Gemini, &response);
        assert_eq!(
            encoded["candidates"][0]["content"]["parts"][0]["fileData"]["fileUri"],
            *uri
        );
        let events = decode_sse(Protocol::Gemini, &format!("data: {}\n\n", encoded)).unwrap();
        assert!(events.iter().any(
            |event| matches!(event, StreamEvent::Content(block) if response.content.contains(block))
        ));
        for target in [
            Protocol::OpenAI,
            Protocol::Anthropic,
            Protocol::OpenAIResponses,
        ] {
            let wire = encode_request(target, &request, "upstream").unwrap();
            assert!(
                wire.to_string().contains(uri.as_str().unwrap()),
                "{target:?}: {wire}"
            );
        }
    }
}

#[test]
fn file_data_urls_normalize_payload_and_roundtrip_across_protocols() {
    const PAYLOAD: &str = "JVBERg==";
    for media_type in ["application/pdf", "text/plain;charset=utf-8"] {
        let data_url = format!("data:{media_type};base64,{PAYLOAD}");
        for inbound in [Protocol::OpenAI, Protocol::OpenAIResponses] {
            let request = if inbound == Protocol::OpenAIResponses {
                sepia_gateway::responses::decode_request_with_context(json!({
                    "model":"alias", "input":[{"role":"user","content":[
                        {"type":"input_file","file_data":data_url,"filename":"notes.pdf"}
                    ]}]
                }))
                .unwrap()
                .0
            } else {
                decode_request(inbound, json!({"model":"alias","messages":[{"role":"user","content":[
                    {"type":"file","file":{"file_data":data_url,"media_type":"application/octet-stream","filename":"notes.pdf"}}
                ]}]}), None).unwrap()
            };
            assert_eq!(
                request.messages[0].content,
                vec![ContentBlock::File {
                    url: None,
                    data: Some(PAYLOAD.into()),
                    media_type: Some(media_type.into()),
                    filename: Some("notes.pdf".into()),
                    file_id: None,
                }]
            );
            let anthropic = encode_request(Protocol::Anthropic, &request, "upstream").unwrap();
            assert_eq!(
                anthropic["messages"][0]["content"][0]["source"]["data"],
                PAYLOAD
            );
            assert_eq!(
                anthropic["messages"][0]["content"][0]["source"]["media_type"],
                media_type
            );
            let gemini = encode_request(Protocol::Gemini, &request, "upstream").unwrap();
            assert_eq!(
                gemini["contents"][0]["parts"][0]["inlineData"]["data"],
                PAYLOAD
            );
            assert_eq!(
                gemini["contents"][0]["parts"][0]["inlineData"]["mimeType"],
                media_type
            );
            let openai = encode_request(Protocol::OpenAI, &request, "upstream").unwrap();
            assert_eq!(
                openai["messages"][0]["content"][0]["file"]["file_data"],
                data_url
            );
            let reparsed = decode_request(Protocol::OpenAI, openai, None).unwrap();
            assert_eq!(reparsed.messages[0].content, request.messages[0].content);
            let responses =
                encode_request(Protocol::OpenAIResponses, &request, "upstream").unwrap();
            assert_eq!(responses["input"][0]["content"][0]["file_data"], data_url);
            let (reparsed, _) =
                sepia_gateway::responses::decode_request_with_context(responses).unwrap();
            assert_eq!(reparsed.messages[0].content, request.messages[0].content);
        }
    }
}

#[test]
fn anthropic_text_documents_encode_real_base64_without_changing_bytes() {
    use base64::{Engine, engine::general_purpose::STANDARD};
    for original in ["Plain text document", "aGVsbG8=", "文档📝", ""] {
        let request = decode_request(
            Protocol::Anthropic,
            json!({"model":"alias","max_tokens":32,"messages":[{"role":"user","content":[
                {"type":"document","title":"notes.txt","source":{"type":"text","media_type":"text/plain","data":original}}
            ]}]}),
            None,
        ).unwrap();
        let native = encode_request(Protocol::Anthropic, &request, "upstream").unwrap();
        let source = &native["messages"][0]["content"][0]["source"];
        assert_eq!(source["type"], "base64");
        assert_eq!(source["media_type"], "text/plain");
        let payload = source["data"].as_str().unwrap();
        assert_eq!(STANDARD.decode(payload).unwrap(), original.as_bytes());
        let gemini = encode_request(Protocol::Gemini, &request, "upstream").unwrap();
        assert_eq!(
            gemini["contents"][0]["parts"][0]["inlineData"]["data"],
            payload
        );
        assert_eq!(
            gemini["contents"][0]["parts"][0]["inlineData"]["mimeType"],
            "text/plain"
        );
        let responses = encode_request(Protocol::OpenAIResponses, &request, "upstream").unwrap();
        assert_eq!(
            responses["input"][0]["content"][0]["file_data"],
            format!("data:text/plain;base64,{payload}")
        );
        let reparsed = decode_request(Protocol::Anthropic, native, None).unwrap();
        assert_eq!(reparsed.messages[0].content, request.messages[0].content);
    }
}

#[test]
fn responses_reasoning_replay_keeps_native_order_without_becoming_chat_text() {
    let reasoning = json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"private summary"}],"encrypted_content":"opaque-state"});
    let input = json!([
        {"role":"user","content":"Weather?"},
        {"role":"developer","content":"Keep reasoning private"},
        reasoning,
        {"type":"function_call","call_id":"call_weather","name":"weather","arguments":"{}"},
        {"type":"function_call_output","call_id":"call_weather","output":"sunny"},
        {"type":"reasoning","id":"rs_2","summary":[]},
        {"role":"assistant","content":[{"type":"output_text","text":"It is sunny"}]},
        {"role":"user","content":"Continue"},
        {"type":"reasoning","id":"rs_3","summary":[]}
    ]);
    let (request, context) = sepia_gateway::responses::decode_request_with_context(json!({
        "model":"chat", "instructions":"Be helpful", "input":input
    }))
    .unwrap();
    assert_eq!(context.input_items, input.as_array().unwrap().clone());
    let native = encode_request(Protocol::OpenAIResponses, &request, "upstream").unwrap();
    assert_eq!(native["instructions"], "Be helpful\nKeep reasoning private");
    assert_eq!(native["input"][1], reasoning);
    assert_eq!(native["input"][2]["call_id"], "call_weather");
    assert_eq!(native["input"][3]["output"], "sunny");
    assert_eq!(native["input"][4]["id"], "rs_2");
    assert_eq!(native["input"][5]["content"][0]["text"], "It is sunny");
    assert_eq!(native["input"][6]["content"][0]["text"], "Continue");
    assert_eq!(native["input"][7]["id"], "rs_3");
    for protocol in [Protocol::OpenAI, Protocol::Anthropic, Protocol::Gemini] {
        let wire = encode_request(protocol, &request, "upstream").unwrap();
        assert!(
            !wire.to_string().contains("private summary"),
            "{protocol:?}: {wire}"
        );
        assert!(
            !wire.to_string().contains("opaque-state"),
            "{protocol:?}: {wire}"
        );
        let decoded = decode_request(protocol, wire, Some("upstream")).unwrap();
        assert_eq!(decoded.messages.len(), 5, "{protocol:?}");
        assert_eq!(decoded.messages.last().unwrap().text, "Continue");
    }
    // Unknown input items and unknown roles/content parts degrade instead of
    // failing the request; only malformed known items still error.
    let tolerant = sepia_gateway::responses::decode_request_with_context(json!({
        "model":"chat",
        "input":[
            {"type":"unknown_item","id":"x1"},
            {"type":"message","role":"narrator","content":[{"type":"future_part","text":"hi"},{"type":"input_text","text":"ok"}]}
        ]
    }))
    .unwrap();
    assert_eq!(
        tolerant.1.input_items.len(),
        2,
        "unknown items stay in the replay record"
    );
    assert_eq!(tolerant.0.messages.len(), 2);
    assert_eq!(
        tolerant.0.messages[1].role,
        sepia_gateway::protocol::Role::User
    );
    assert!(
        sepia_gateway::responses::decode_request(json!({
            "model":"chat", "input":[{"type":"reasoning","summary":[],"encrypted_content":42}]
        }))
        .is_err()
    );
}

#[test]
fn openai_and_anthropic_tolerate_unknown_roles_and_thinking_parts() {
    use sepia_gateway::protocol::{Protocol, decode_request};
    let openai = decode_request(
        Protocol::OpenAI,
        json!({"model":"m","messages":[
            {"role":"user","content":[{"type":"thinking","thinking":"private"},{"type":"text","text":"hi"}]},
            {"role":"narrator","content":"continue"}
        ]}),
        None,
    )
    .unwrap();
    assert_eq!(openai.messages.len(), 2);
    assert_eq!(
        openai.messages[0].text, "hi",
        "thinking part must not leak into chat text"
    );
    assert_eq!(openai.messages[1].role, sepia_gateway::protocol::Role::User);
    // Re-encoding for any upstream drops the opaque thinking part entirely.
    let wire = encode_request(Protocol::OpenAI, &openai, "upstream").unwrap();
    assert!(!wire.to_string().contains("private"), "{wire}");
    let anthropic = decode_request(
        Protocol::Anthropic,
        json!({"model":"m","max_tokens":8,"messages":[
            {"role":"developer","content":"sys"},
            {"role":"user","content":[{"type":"thinking","thinking":"secret"},{"type":"text","text":"hello"}]}
        ]}),
        None,
    )
    .unwrap();
    assert_eq!(anthropic.messages.len(), 2);
    assert_eq!(anthropic.messages[1].text, "hello");
}

#[test]
fn anthropic_thinking_content_blocks_are_supported_in_requests_and_responses() {
    let thinking =
        json!({"type":"thinking","thinking":"private reasoning","signature":"opaque-signature"});
    let redacted = json!({"type":"redacted_thinking","data":"opaque-redacted"});
    let request = decode_request(
        Protocol::Anthropic,
        json!({"model":"alias","max_tokens":64,"messages":[
            {"role":"assistant","content":[thinking.clone(),redacted.clone()]}
        ]}),
        None,
    )
    .unwrap();
    let native_request = encode_request(Protocol::Anthropic, &request, "upstream").unwrap();
    assert_eq!(
        native_request["messages"][0]["content"],
        json!([thinking.clone(), redacted.clone()])
    );
    for protocol in [
        Protocol::OpenAI,
        Protocol::Gemini,
        Protocol::OpenAIResponses,
    ] {
        let wire = encode_request(protocol, &request, "upstream").unwrap();
        assert!(
            !wire.to_string().contains("private reasoning"),
            "{protocol:?}: {wire}"
        );
        assert!(
            !wire.to_string().contains("opaque-signature"),
            "{protocol:?}: {wire}"
        );
        assert!(
            !wire.to_string().contains("opaque-redacted"),
            "{protocol:?}: {wire}"
        );
    }

    let response = decode_response(Protocol::Anthropic, json!({
        "id":"msg_1","model":"upstream","stop_reason":"end_turn","usage":{"input_tokens":1,"output_tokens":3},
        "content":[{"type":"text","text":"Answer"},thinking,redacted]
    })).unwrap();
    let native_response = encode_response(Protocol::Anthropic, &response);
    assert_eq!(native_response["content"][1], thinking);
    assert_eq!(native_response["content"][2], redacted);
    for protocol in [
        Protocol::OpenAI,
        Protocol::Gemini,
        Protocol::OpenAIResponses,
    ] {
        let wire = encode_response(protocol, &response);
        assert!(
            !wire.to_string().contains("private reasoning"),
            "{protocol:?}: {wire}"
        );
        assert!(
            !wire.to_string().contains("opaque-signature"),
            "{protocol:?}: {wire}"
        );
        assert!(
            !wire.to_string().contains("opaque-redacted"),
            "{protocol:?}: {wire}"
        );
    }
}
#[test]
fn anthropic_sse_thinking_deltas_are_supported() {
    let mut decoder = SseDecoder::new(Protocol::Anthropic);
    let start = decoder.decode("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\",\"signature\":\"\"}}\n\n").unwrap();
    assert!(start.is_empty());
    let think = decoder.decode("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"private reasoning\"}}\n\n").unwrap();
    assert!(think.is_empty());
    let signature = decoder.decode("event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"opaque-signature\"}}\n\n").unwrap();
    assert!(signature.is_empty());
    let events = decoder
        .decode(
            "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        )
        .unwrap();
    assert_eq!(
        events,
        vec![StreamEvent::Content(ContentBlock::AnthropicThinking(
            json!({
                "type":"thinking","thinking":"private reasoning","signature":"opaque-signature"
            })
        ))]
    );
    let native = encode_sse(Protocol::Anthropic, &events);
    assert!(native.contains("opaque-signature"));
    for protocol in [
        Protocol::OpenAI,
        Protocol::Gemini,
        Protocol::OpenAIResponses,
    ] {
        let wire = encode_sse(protocol, &events);
        assert!(!wire.contains("private reasoning"), "{protocol:?}: {wire}");
        assert!(!wire.contains("opaque-signature"), "{protocol:?}: {wire}");
    }
    let redacted = decoder.decode("event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":2,\"content_block\":{\"type\":\"redacted_thinking\",\"data\":\"opaque-redacted\"}}\n\n").unwrap();
    assert_eq!(
        redacted,
        vec![StreamEvent::Content(ContentBlock::AnthropicThinking(
            json!({
                "type":"redacted_thinking","data":"opaque-redacted"
            })
        ))]
    );
    assert!(!encode_sse(Protocol::Anthropic, &redacted).is_empty());
    for protocol in [
        Protocol::OpenAI,
        Protocol::Gemini,
        Protocol::OpenAIResponses,
    ] {
        let wire = encode_sse(protocol, &redacted);
        assert!(!wire.contains("opaque-redacted"), "{protocol:?}: {wire}");
    }
}

#[test]
fn responses_unknown_items_preserve_native_order_without_corrupting_reasoning() {
    let unknown = json!({"type":"future_item","id":"future-1","payload":{"text":"opaque"}});
    let reasoning = json!({"type":"reasoning","id":"rs-1","encrypted_content":"ciphertext"});
    for input in [
        json!([unknown, reasoning, {"role":"user","content":"hello"}]),
        json!([{"role":"system","content":"instructions"}, unknown, {"role":"user","content":"hello"}, reasoning]),
        json!([unknown]),
    ] {
        let (request, context) = sepia_gateway::responses::decode_request_with_context(json!({
            "model":"chat", "input":input
        }))
        .unwrap();
        assert_eq!(context.input_items, input.as_array().unwrap().clone());
        let native = encode_request(Protocol::OpenAIResponses, &request, "upstream").unwrap();
        let native_items = native["input"].as_array().unwrap();
        let opaque_ids: Vec<_> = native_items
            .iter()
            .filter_map(|item| item.get("id"))
            .collect();
        let expected_ids: Vec<_> = input
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|item| item.get("id"))
            .collect();
        assert_eq!(opaque_ids, expected_ids);
        assert_eq!(
            native_items.iter().find(|item| item["id"] == "future-1"),
            Some(&unknown)
        );
        for protocol in [Protocol::OpenAI, Protocol::Anthropic, Protocol::Gemini] {
            let wire = encode_request(protocol, &request, "upstream").unwrap();
            assert!(!wire.to_string().contains("opaque"), "{protocol:?}: {wire}");
            assert!(
                !wire.to_string().contains("ciphertext"),
                "{protocol:?}: {wire}"
            );
        }
    }
}

#[test]
fn gemini_cross_frame_tool_calls_keep_unique_indices_through_chat_and_responses() {
    let first = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_a\",\"name\":\"first\",\"args\":{\"city\":\"Paris\"}}}]}}]}\n\n";
    let second = "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"functionCall\":{\"id\":\"call_b\",\"name\":\"second\",\"args\":{\"n\":2}}}]},\"finishReason\":\"STOP\"}]}\n\n";
    let mut decoder = SseDecoder::new(Protocol::Gemini);
    let mut events = decoder.decode(first).unwrap();
    events.extend(decoder.decode(second).unwrap());
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                StreamEvent::ToolCallStart { index, id, .. } => Some((*index, id.as_str())),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![(0, "call_a"), (1, "call_b")]
    );

    let chat_wire = encode_sse(Protocol::OpenAI, &events);
    let chat_frames: Vec<Value> = chat_wire
        .split("\n\n")
        .filter_map(|block| block.lines().find_map(|line| line.strip_prefix("data: ")))
        .filter(|data| *data != "[DONE]")
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let mut chat_calls: std::collections::BTreeMap<u64, (String, String, String)> =
        std::collections::BTreeMap::new();
    for frame in &chat_frames {
        if let Some(calls) = frame["choices"][0]["delta"]["tool_calls"].as_array() {
            for call in calls {
                let entry = chat_calls
                    .entry(call["index"].as_u64().unwrap())
                    .or_default();
                if let Some(id) = call["id"].as_str() {
                    entry.0 = id.into();
                }
                if let Some(name) = call["function"]["name"].as_str() {
                    entry.1 = name.into();
                }
                if let Some(arguments) = call["function"]["arguments"].as_str() {
                    entry.2.push_str(arguments);
                }
            }
        }
    }
    assert_eq!(chat_calls.len(), 2);
    assert_eq!(
        chat_calls[&0],
        (
            "call_a".to_owned(),
            "first".to_owned(),
            "{\"city\":\"Paris\"}".to_owned()
        )
    );
    assert_eq!(
        chat_calls[&1],
        (
            "call_b".to_owned(),
            "second".to_owned(),
            "{\"n\":2}".to_owned()
        )
    );

    let mut encoder = sepia_gateway::responses::StreamEncoder::new("resp".into(), "model".into());
    let wire = encoder.encode(&events);
    let frames: Vec<Value> = wire
        .lines()
        .filter_map(|line| line.strip_prefix("data: "))
        .map(|data| serde_json::from_str(data).unwrap())
        .collect();
    let terminal = frames
        .iter()
        .find(|frame| frame["type"] == "response.completed")
        .expect("response.completed");
    let calls: Vec<_> = terminal["response"]["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(calls.len(), 2);
    assert_eq!(
        (
            calls[0]["call_id"].as_str(),
            calls[0]["name"].as_str(),
            calls[0]["arguments"].as_str()
        ),
        (Some("call_a"), Some("first"), Some("{\"city\":\"Paris\"}"))
    );
    assert_eq!(
        (
            calls[1]["call_id"].as_str(),
            calls[1]["name"].as_str(),
            calls[1]["arguments"].as_str()
        ),
        (Some("call_b"), Some("second"), Some("{\"n\":2}"))
    );

    let saved = decode_response(Protocol::OpenAIResponses, terminal["response"].clone()).unwrap();
    let replay = encode_response(Protocol::OpenAIResponses, &saved);
    let replayed: Vec<_> = replay["output"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|item| item["type"] == "function_call")
        .collect();
    assert_eq!(replayed.len(), 2);
    assert_eq!(replayed[0]["call_id"], "call_a");
    assert_eq!(replayed[0]["arguments"], "{\"city\":\"Paris\"}");
    assert_eq!(replayed[1]["call_id"], "call_b");
    assert_eq!(replayed[1]["arguments"], "{\"n\":2}");
}
