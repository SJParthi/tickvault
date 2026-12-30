# S7-Step2 / Phase 8.1: Terraform outputs.

output "instance_id" {
  description = "EC2 instance ID — use in aws ssm start-session --target"
  value       = aws_instance.tv_app.id
}

output "elastic_ip" {
  description = "The KEPT fixed public address while enable_eip=true. When enable_eip=false (Quote 73, 2026-12-30), returns a constant string so daily scheduled Terraform plans never drift as the dynamic public IP changes on EC2 start."
  value       = var.enable_eip ? aws_eip.tv_app[0].public_ip : "none (dynamic public IP — Quote 73)"
}

output "vpc_id" {
  description = "VPC ID for troubleshooting"
  value       = aws_vpc.dlt.id
}

output "sns_topic_arn" {
  description = "SNS topic ARN for CloudWatch alarm targets"
  value       = aws_sns_topic.tv_alerts.arn
}

output "log_group_name" {
  description = "CloudWatch log group for systemd journal + app logs"
  value       = aws_cloudwatch_log_group.tv_app.name
}

output "cold_bucket_name" {
  description = "S3 cold-storage bucket for tick archival"
  value       = aws_s3_bucket.tv_cold.id
}

output "ssh_command" {
  description = "One-liner to SSH in while the fixed address is enabled (enable_eip=true); when enable_eip=false (Quote 73), returns a constant reminder to use ssm_session_command with zero output drift."
  value       = var.enable_eip ? "ssh -i ~/.ssh/${var.key_name}.pem ec2-user@${aws_eip.tv_app[0].public_ip}" : "use ssm_session_command (no fixed public IP)"
}

output "ssm_session_command" {
  description = "One-liner to open a Session Manager shell (no SSH key needed)"
  value       = "aws ssm start-session --region ${var.aws_region} --target ${aws_instance.tv_app.id}"
}

# output "dashboard_url" REMOVED 2026-11-11 with the CloudWatch operator
# dashboard (operator Quote 53, card "Delete the CloudWatch dashboard";
# reverses Quote 37's "dashboard KEPT"). The operator portal and Telegram stay.

output "portal_git_sha" {
  description = "B9 deploy provenance: git SHA of the repo tree this terraform state was last applied from (CI-set; \"unknown\" for local applies)"
  value       = var.portal_git_sha
}

output "binary_git_sha_ssm_param" {
  description = "B9 deploy provenance: SSM param holding the git SHA of the last successfully deployed binary (written by deploy-aws.yml after a verified swap)"
  value       = "/tickvault/${var.environment}/deploy/binary-git-sha"
}

output "brutex_readonly_role_arn" {
  description = "Owner Quote 60: the read-only role Brutex switches into from the owner's Mac login (role_arn in the [profile brutex] of ~/.aws/config)"
  value       = aws_iam_role.brutex_readonly.arn
}
