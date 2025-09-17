use anyhow::Result;
use clap::{Arg, Command};
use dialoguer::Confirm;
use glob::glob;
use regex::Regex;
use reqwest;
use serde::{Deserialize, Serialize};
use serde_json;
use std::env;
use std::fs;
use std::io::{self, BufRead, BufReader, Write};
use std::process::Command as ProcessCommand;
use tokio;
use termcolor::{Color, ColorChoice, ColorSpec, StandardStream, WriteColor};


#[derive(Debug, Serialize, Deserialize)]
struct GeminiContent {
    parts: Vec<GeminiPart>,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiPart {
    text: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiRequest {
    contents: Vec<GeminiContent>,
    #[serde(rename = "generationConfig")]
    generation_config: GeminiGenerationConfig,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiGenerationConfig {
    temperature: f32,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiCandidate {
    content: GeminiContent,
}

#[derive(Debug, Serialize, Deserialize)]
struct GeminiResponse {
    candidates: Vec<GeminiCandidate>,
}

fn sample_jsonl_file(file_path: &str, max_lines: usize) -> Result<String> {
    let file = fs::File::open(file_path)?;
    let reader = BufReader::new(file);
    let mut all_lines = Vec::new();
    let mut total_lines = 0;
    
    // Collect all lines first
    for line in reader.lines() {
        let line = line?;
        if !line.trim().is_empty() {
            total_lines += 1;
            all_lines.push(line);
        }
    }

    if all_lines.is_empty() {
        return Ok("File appears to be empty or contains no valid JSON lines".to_string());
    }

    // Simple statistical sampling: take ~10% of file or max_lines, whichever is smaller
    let target_sample_size = std::cmp::min(max_lines, std::cmp::max(3, total_lines / 10));

    let mut sample_lines = Vec::new();

    if total_lines <= target_sample_size {
        // If file is small, take all lines
        sample_lines = all_lines;
    } else {
        // Statistical sampling: take evenly distributed lines
        let step = total_lines / target_sample_size;

        for i in 0..target_sample_size {
            let idx = i * step;
            if let Some(line) = all_lines.get(idx) {
                sample_lines.push(line.clone());
            }
        }

        // Always include the last line for completeness
        if let Some(last_line) = all_lines.last() {
            if !sample_lines.iter().any(|s| s == last_line) {
                sample_lines.push(last_line.clone());
            }
        }
    }

    let sample_text = format!(
        "Sample of {} lines from {} total lines:\n{}",
        sample_lines.len(),
        total_lines,
        sample_lines.join("\n")
    );
    
    Ok(sample_text)
}

fn shell_escape(s: &str) -> String {
    format!("'{}'", s.replace("'", "'\"'\"'"))
}

fn validate_jq_command(command: &str) -> Result<(), String> {
    let dangerous_patterns = vec![
        r"rm\s+-rf",
        r"sudo",
        r"chmod",
        r"chown",
        r">/",
        r"wget",
        r"curl.*>",
        r"dd\s+",
        r"mkfs",
        r"fdisk",
        r"mount",
        r"umount",
    ];
    
    for pattern in dangerous_patterns {
        let re = Regex::new(pattern).unwrap();
        if re.is_match(command) {
            return Err(format!("Potentially dangerous command detected: {}", pattern));
        }
    }
    
    let trimmed_command = command.trim_start();
    if !trimmed_command.starts_with("jq") && !trimmed_command.starts_with("cat") && !trimmed_command.starts_with(".") && !trimmed_command.starts_with("[") {
        return Err("Command must start with 'jq', safe piping commands, or valid jq expression".to_string());
    }
    
    Ok(())
}

async fn query_gemini(prompt: &str, file_info: &str) -> Result<String> {
    let api_key = env::var("GEMINI_API_KEY")
        .map_err(|_| anyhow::anyhow!("GEMINI_API_KEY environment variable not found. Please set it with your Google AI API key."))?;

    let full_prompt = format!(
        "You are a jq command generator. Based on the sample data below and the user's request, generate the most appropriate jq command.

        User's request: {}

        Sample data from the file:
        {}


        Instructions:
        - Analyze the sample data structure carefully
        - Make educated guesses about field names, types, and patterns based on what you see
        - Generate a jq command that best matches the user's intent
        - Use -s (slurp) flag for cleaner output when appropriate
        - Filter out empty/null values by default unless requested otherwise
        - Use correct jq syntax: 'type' not 'typeof', '.[]?' for safe array access
        - Do NOT include file paths in the command - only the jq expression
        - Always respond in this exact format:

        EXPLANATION: [One sentence explaining what the jq command will do]
        COMMAND: jq -s '[jq expression here]'",
        file_info,
        prompt
    );

    let request = GeminiRequest {
        contents: vec![GeminiContent {
            parts: vec![GeminiPart {
                text: full_prompt,
            }],
        }],
        generation_config: GeminiGenerationConfig {
            temperature: 0.1,
            max_output_tokens: 200,
        },
    };

    let client = reqwest::Client::new();
    let response = client
        .post(&format!("https://generativelanguage.googleapis.com/v1beta/models/gemini-1.5-flash:generateContent?key={}", api_key))
        .header("Content-Type", "application/json")
        .json(&request)
        .send()
        .await?;

    if !response.status().is_success() {
        let status = response.status();
        let text = response.text().await?;
        return Err(anyhow::anyhow!(
            "Gemini API request failed with status {}: {}",
            status,
            text
        ));
    }

    let gemini_response: GeminiResponse = response.json().await?;

    if gemini_response.candidates.is_empty() || gemini_response.candidates[0].content.parts.is_empty() {
        return Err(anyhow::anyhow!("No response from Gemini"));
    }

    let response_text = gemini_response.candidates[0].content.parts[0].text.trim();

    // Parse the structured response
    let mut explanation = String::new();
    let mut command = String::new();

    for line in response_text.lines() {
        if let Some(exp) = line.strip_prefix("EXPLANATION:") {
            explanation = exp.trim().to_string();
        } else if let Some(cmd) = line.strip_prefix("COMMAND:") {
            command = cmd.trim().to_string();
        }
    }

    // Return structured response
    Ok(format!("EXPLANATION: {}\nCOMMAND: {}", explanation, command))
}

fn expand_file_paths(path_pattern: &str) -> Result<Vec<String>> {
    let mut files = Vec::new();
    
    for entry in glob(path_pattern)? {
        match entry {
            Ok(path) => {
                if let Some(path_str) = path.to_str() {
                    files.push(path_str.to_string());
                }
            }
            Err(e) => eprintln!("Error reading path: {}", e),
        }
    }
    
    if files.is_empty() {
        return Err(anyhow::anyhow!("No files found matching pattern: {}", path_pattern));
    }
    
    Ok(files)
}

#[tokio::main]
async fn main() -> Result<()> {
    let matches = Command::new("iq")
        .version("0.1.0")
        .about("Query JSONL files using natural language")
        .arg(
            Arg::new("query")
                .help("Natural language description of what to find")
                .required(true)
                .index(1),
        )
        .arg(
            Arg::new("path")
                .long("path")
                .help("Path to JSONL file(s), supports glob patterns")
                .value_name("PATH"),
        )
        .get_matches();

    let query = matches.get_one::<String>("query").unwrap();
    let file_path = matches.get_one::<String>("path");

    let file_info = if let Some(path) = file_path {
        let files = expand_file_paths(path)?;
        let mut context_parts = vec![format!("Querying files: {}", files.join(", "))];
        
        // Sample the first file for context (limit to 8 lines)
        if let Some(first_file) = files.first() {
            match sample_jsonl_file(first_file, 8) {
                Ok(sample) => {
                    context_parts.push(format!("File structure sample from {}:\n{}", first_file, sample));
                },
                Err(e) => {
                    context_parts.push(format!("Could not read file {}: {}", first_file, e));
                }
            }
        }
        
        context_parts.join("\n\n")
    } else {
        "No specific file provided - user will specify in their query".to_string()
    };

    print!("Sampling...");
    std::io::stdout().flush()?;

    let gemini_response = query_gemini(query, &file_info).await?;

    // Parse the structured response
    let mut explanation = String::new();
    let mut jq_command = String::new();

    for line in gemini_response.lines() {
        if let Some(exp) = line.strip_prefix("EXPLANATION:") {
            explanation = exp.trim().to_string();
        } else if let Some(cmd) = line.strip_prefix("COMMAND:") {
            jq_command = cmd.trim().to_string();
        }
    }

    // Clear the "Sampling..." line and replace with strategy
    print!("\r");
    for _ in 0.."Sampling...".len() {
        print!(" ");
    }
    print!("\r");

    let mut stdout = StandardStream::stdout(ColorChoice::Auto);

    // Print explanation in green
    if stdout.set_color(ColorSpec::new().set_fg(Some(Color::Green))).is_ok() {
        writeln!(&mut stdout, "{}", explanation)?;
        stdout.reset()?;
    } else {
        // Fallback to ANSI escape codes
        println!("\x1b[32m{}\x1b[0m", explanation);
    }

    println!(); // Additional newline
    println!("Run:");

    // Print command in blue
    if stdout.set_color(ColorSpec::new().set_fg(Some(Color::Blue))).is_ok() {
        writeln!(&mut stdout, "{}", jq_command)?;
        stdout.reset()?;
    } else {
        // Fallback to ANSI escape codes
        println!("\x1b[34m{}\x1b[0m", jq_command);
    }

    stdout.flush()?;

    match validate_jq_command(&jq_command) {
        Ok(_) => {},
        Err(e) => {
            eprintln!("Safety check failed: {}", e);
            return Ok(());
        }
    }

    if Confirm::new()
        .with_prompt("")
        .interact()?
    {
        if let Some(path) = file_path {
            let files = expand_file_paths(path)?;
            for file in files {
                // Clear the confirmation prompt and move up to clear the command
                // Move cursor up one line (to the command line) and clear everything
                print!("\x1b[1A"); // Move up 1 line
                print!("\r");      // Go to start of line
                for _ in 0..100 {  // Clear the line
                    print!(" ");
                }
                print!("\r");      // Return to start

                println!(); // Add newline between command and output

                // Execute the command with full path to jq
                let jq_path = "/opt/homebrew/bin/jq"; // Use full path
                let jq_command_with_path = if jq_command.trim().starts_with("jq -s ") {
                    format!("{} -s{}", jq_path, &jq_command[5..]) // Replace "jq -s" with full path + -s
                } else if jq_command.trim().starts_with("jq ") {
                    format!("{}{}", jq_path, &jq_command[2..]) // Replace "jq" with full path
                } else if jq_command.trim().starts_with(".") || jq_command.trim().starts_with("[") {
                    // Bare jq expression - add jq -s prefix
                    format!("{} -s '{}'", jq_path, jq_command.trim())
                } else {
                    jq_command.clone()
                };
                let full_command = format!("cat '{}' | {}", file, jq_command_with_path);
                let output = ProcessCommand::new("sh")
                    .arg("-c")
                    .arg(&full_command)
                    .output()?;

                if output.status.success() {
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    if stdout.trim().is_empty() {
                        println!("No results found");
                    } else {
                        print!("{}", stdout);
                    }
                } else {
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    if stderr.contains("jq: command not found") || stderr.contains("jq: not found") {
                        eprintln!("Error: jq is not installed");
                        eprintln!("Install with: brew install jq (macOS) or sudo apt install jq (Ubuntu)");
                    } else {
                        eprintln!("Command failed: {}", stderr.trim());
                    }
                }
            }
        } else {
            println!("\nNo file specified. Run this command manually:");
            println!("cat your_file.jsonl | {}", jq_command);
        }
    } else {
        // Clear the confirmation prompt and move up to clear the command
        print!("\x1b[1A"); // Move up 1 line
        print!("\r");      // Go to start of line
        for _ in 0..100 {  // Clear the line
            print!(" ");
        }
        print!("\rCancelled.\n");
    }

    Ok(())
}
